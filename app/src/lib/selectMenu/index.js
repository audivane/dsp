// Keep focus, form submission, validation and framework state on the real select.
// Only the open list is transient. Touch and forced colors use the system picker.
export function installSelectMenus() {
  const listeners = new AbortController();
  const native = matchMedia("(pointer: coarse), (forced-colors: active)");
  let current;

  function eligible(el) {
    return el instanceof HTMLSelectElement && !native.matches && !el.multiple &&
      el.size <= 1 && !el.matches(":disabled") && el.options.length;
  }

  function close() {
    current?.dispose();
    current = undefined;
  }

  function onDown(e) {
    if (current?.menu.contains(e.target)) return;
    const toggle = current?.select === e.target;
    close();
    if (e.button !== 0 || e.defaultPrevented || !eligible(e.target)) return;
    e.preventDefault();
    if (!toggle) open(e.target);
  }

  function onKey(e) {
    if (e.defaultPrevented || e.ctrlKey || e.metaKey || !eligible(e.target)) return;
    const key = e.key;
    if (key === "Tab") return close();
    if (!current && !["Enter", " ", "ArrowDown", "ArrowUp", "F4"].includes(key)) return;
    if (e.altKey && !["ArrowDown", "ArrowUp"].includes(key)) return;
    e.preventDefault();
    e.stopPropagation();
    if (!current) {
      if (!e.repeat) open(e.target);
    } else if (key === "Escape" || key === "F4" || (e.altKey && key === "ArrowUp")) {
      close();
    } else {
      current.key(key);
    }
  }

  function open(select) {
    select.focus({ preventScroll: true });
    if (document.activeElement !== select) return;
    const menu = document.createElement("div");
    menu.id = menu.className = "av-select-menu";
    menu.setAttribute("role", "listbox");
    menu.setAttribute("aria-label", select.getAttribute("aria-label") || select.labels[0]?.innerText || select.title || "Options");
    const rows = new Map();
    for (const child of select.children) {
      if (child.hidden) continue;
      if (child instanceof HTMLOptGroupElement) {
        const group = document.createElement("div");
        group.setAttribute("role", "group");
        group.setAttribute("aria-label", child.label);
        const heading = document.createElement("div");
        heading.className = "av-select-heading";
        heading.textContent = child.label;
        group.append(heading);
        for (const option of child.children) add(option, group);
        menu.append(group);
      } else {
        add(child, menu);
      }
    }
    function add(option, parent) {
      if (!(option instanceof HTMLOptionElement) || option.hidden) return;
      const row = document.createElement("div");
      row.id = menu.id + "-" + option.index;
      row.setAttribute("role", "option");
      row.setAttribute("aria-selected", String(option.selected));
      row.textContent = option.label;
      row.title = option.title;
      parent.append(row);
      if (option.matches(":disabled")) row.setAttribute("aria-disabled", "true");
      else rows.set(option, row);
    }

    const options = [...rows.keys()];
    const saved = ["aria-expanded", "aria-controls", "aria-activedescendant"].map(name => [name, select.getAttribute(name)]);
    select.setAttribute("aria-expanded", "true");
    select.setAttribute("aria-controls", menu.id);
    if (menu.showPopover) menu.setAttribute("popover", "manual");
    (select.closest("dialog[open]") || document.body).append(menu);
    menu.showPopover?.();

    const box = select.getBoundingClientRect();
    const margin = 8;
    const gap = 5;
    menu.style.minWidth = Math.min(box.width, innerWidth - 2 * margin) + "px";
    const below = innerHeight - box.bottom - margin - gap;
    const above = box.top - margin - gap;
    const flip = below < menu.offsetHeight && above > below;
    menu.style.maxHeight = Math.min(360, flip ? above : below) + "px";
    menu.style.left = Math.max(margin, Math.min(box.left, innerWidth - margin - menu.offsetWidth)) + "px";
    menu.style.top = (flip ? box.top - gap - menu.offsetHeight : box.bottom + gap) + "px";

    let active;
    function highlight(option, reveal = true) {
      if (!option || !rows.has(option)) return;
      rows.get(active)?.classList.remove("av-active");
      active = option;
      const row = rows.get(option);
      row.classList.add("av-active");
      select.setAttribute("aria-activedescendant", row.id);
      if (reveal) {
        const top = row.offsetTop - menu.scrollTop;
        if (top < 4) menu.scrollTop += top - 4;
        else if (top + row.offsetHeight > menu.clientHeight - 4)
          menu.scrollTop += top + row.offsetHeight - menu.clientHeight + 4;
      }
    }
    highlight(options.find(o => o.selected) || options[0]);

    function choose(option) {
      if (!rows.has(option) || option.matches(":disabled") || !eligible(select)) return;
      close();
      if (option.selected) return;
      select.selectedIndex = option.index;
      select.dispatchEvent(new Event("input", { bubbles: true }));
      select.dispatchEvent(new Event("change", { bubbles: true }));
    }
    menu.onmousedown = e => {
      e.stopPropagation();
      e.preventDefault();
    };
    menu.onpointerdown = e => e.stopPropagation();
    for (const [option, row] of rows) {
      row.onmousemove = () => highlight(option, false);
      row.onclick = () => choose(option);
    }

    let search = "";
    let last = 0;
    function key(key) {
      if (key === "Enter" || key === " ") return choose(active);
      const i = options.indexOf(active);
      const page = Math.max(1, Math.floor(menu.clientHeight / (rows.get(active)?.offsetHeight || 32)) - 1);
      const moves = { Home: 0, End: options.length - 1, ArrowDown: i + 1, ArrowUp: i - 1, PageDown: i + page, PageUp: i - page };
      if (Object.hasOwn(moves, key)) {
        search = "";
        highlight(options[Math.max(0, Math.min(options.length - 1, moves[key]))]);
      } else if (key.length === 1) {
        const now = performance.now();
        const letter = key.toLocaleLowerCase();
        search = now - last > 700 || search === letter ? letter : search + letter;
        last = now;
        const start = search.length === 1 ? i + 1 : i;
        highlight(options.slice(start).concat(options.slice(0, start)).find(o => o.label.toLocaleLowerCase().startsWith(search)));
      }
    }

    const observer = new MutationObserver(close);
    observer.observe(select, { childList: true, subtree: true, characterData: true, attributes: true,
      attributeFilter: ["label", "disabled", "hidden", "multiple", "size", "value"] });
    select.addEventListener("blur", close);
    current = {
      select, menu, key,
      dispose() {
        observer.disconnect();
        select.removeEventListener("blur", close);
        menu.remove();
        for (const [name, value] of saved) {
          if (value === null) select.removeAttribute(name);
          else select.setAttribute(name, value);
        }
      },
    };
  }

  const capture = { capture: true, signal: listeners.signal };
  document.addEventListener("mousedown", onDown, capture);
  document.addEventListener("keydown", onKey, capture);
  document.addEventListener("scroll", e => {
    if (current && e.target !== current.menu) close();
  }, capture);
  window.addEventListener("resize", close, capture);
  window.addEventListener("blur", close, { signal: listeners.signal });
  native.addEventListener("change", close, { signal: listeners.signal });
  return () => {
    close();
    listeners.abort();
  };
}
