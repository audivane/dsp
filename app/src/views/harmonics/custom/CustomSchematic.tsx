import { useLayoutEffect, useMemo, useRef, useState } from "react";
import type { CustomCircuit, CustomPart } from "../../../api/generated";
import { customTopology } from "../../../lib/harmonics/customCircuit";
import { displayId, partSummary, pinList } from "./customParts";
import { autoLayout } from "./autoLayout";
import { gilmoreLayout } from "./gilmoreLayout";
import { j113Layout } from "./j113Layout";
import { wirePaths, type Stage, type Placement } from "./schematicGeometry";
import "./customSchematic.css";

const resistor = "M-25 0h5l4-7 8 14 8-14 8 14 8-14 4 7h5";
const capacitor = "M-19 0h15m0-14v28m8-28v28m0-14h15";
const voltage = "M0-21v5M0 16v5M-16 0a16 16 0 1 0 32 0a16 16 0 1 0-32 0M-4-6h8m-4-4v8m-4 9h8";
const ring = "M-8-28a28 28 0 1 0 0 56a28 28 0 0 0 0-56";
function shape(part: CustomPart) {
  const p = "model" in part && part.model.endsWith("_p");
  switch (part.kind) {
    case "resistor":
      return resistor;
    case "capacitor":
      return capacitor;
    case "voltage_source":
      return voltage;
    case "inductor":
      return "M-25 0h5" + "a5 7 0 0 1 10 0".repeat(4) + "h5";
    case "diode":
      return "M-25 0h17v-11L8 0-8 11V0M8-11v22M8 0h17";
    case "current_source":
      return "M0-21v5M0 16v5M-16 0a16 16 0 1 0 32 0a16 16 0 1 0-32 0M0-10V9m-5-6 5 6 5-6";
    case "pot":
      return "M0-34v14l-7 4 14 8-14 8 14 8-14 8 7 4v14M-44 0h39l-7-5m7 5-7 5";
    case "jfet":
      return (
        ring + "M0-34v17h-11M0 34V17h-11M-11-22v44M-44 0h32" + (p ? "M-13-5l-10 5 10 5z" : "M-23-5l10 5-10 5z")
      );
    case "mosfet":
      return (
        ring +
        "M0-34v17h-10M0 34V17h-10M-10-21v10m0 6v10m0 6v10M-16-20v40M-44 0h28M-10 0H5V17H0" +
        (p ? "M-4-4L4 0-4 4z" : "M0-4L-8 0 0 4z")
      );
    case "bjt":
      return (
        ring + "M-44 0h30M-14-16v32M0-34v15L-14-7M0 34V19L-14 7" + (p ? "M-12 9l9 2-5 6z" : "M-1 18l-9-2 5-6z")
      );
    case "triode":
    case "pentode":
      return (
        ring +
        "M0-34v18m-20 0H5M-44 0h23m3 0h5m3 0h5m3 0h5M-19 20v-6H0v20" +
        (part.kind === "pentode" ? "M36-8H2m-3 0h-5m-3 0h-5m-3 0h-5M-22-12h5m3 0h5m3 0h5m3 0h6v26H0" : "")
      );
    case "output_transformer":
      return (
        ("plate_right" in part.pins ? "M-44 0H-17" : "") +
        "M0-34h-17v14" +
        "a7 5 0 0 1 0 10".repeat(4) +
        "v14H0M-6-23v46M-2-23v46M36-8H22V-20H10" +
        "a7 5 0 0 0 0 10".repeat(4)
      );
  }
}

type Props = {
  circuit: CustomCircuit;
  selected: string;
  select: (id: string) => void;
  edited: ReadonlySet<string>;
  /** Optional map from schematic sub-part ID to a parent stock part ID. */
  ownerOf?: ReadonlyMap<string, string>;
};

export function CustomSchematic(props: Props) {
  // A replaced deck starts at Fit. Value edits preserve the viewport and routing.
  const wiring = customTopology(props.circuit);
  return <Drawing key={wiring} {...props} wiring={wiring} />;
}

function Drawing({ circuit, selected, select, edited, ownerOf, wiring }: Props & { wiring: string }) {
  const layout = useMemo(() => j113Layout(circuit) ?? gilmoreLayout(circuit) ?? autoLayout(circuit), [wiring]);
  const paths = useMemo(() => wirePaths(layout.wires), [layout]);
  const parts = new Map(circuit.parts.map(p => [p.id, p]));
  const isSelected = (id: string) => (ownerOf ? ownerOf.get(id) === selected : id === selected);
  const isEdited = (id: string) => edited.has(ownerOf?.get(id) ?? id);
  const nets = new Set(
    circuit.parts.filter(p => isSelected(p.id)).flatMap(p => Object.values(p.pins)),
  );
  const { width, height } = layout;
  const [view, setView] = useState({ x: 0, y: 0, z: 1 });
  const canvas = useRef<SVGSVGElement>(null);
  const drag = useRef<{ x: number; y: number; scale: number; id: number; moved: boolean } | null>(null);

  function frame(x: number, y: number, scale: number) {
    const z = Math.min(64, Math.max(1, scale));
    const bound = (center: number, size: number) =>
      Math.max(0, Math.min(size - size / z, center - size / (2 * z)));
    setView({ x: bound(x, width), y: bound(y, height), z });
  }
  function zoom(factor: number) {
    frame(view.x + width / (2 * view.z), view.y + height / (2 * view.z), view.z * factor);
  }
  function focusStage(stage: Stage) {
    const el = canvas.current;
    if (!el) return;
    const fit = Math.min(el.clientWidth / width, el.clientHeight / height);
    if (!fit) return;
    // Tall stages can fill the height at Fit while leaving tiny labels.
    // Start at the heading and allow panning when even one stage is dense.
    const scale = Math.max(0.84, Math.min(el.clientWidth / (stage.width + 24), el.clientHeight / (stage.height + 24)));
    frame(stage.x + Math.min(stage.width, el.clientWidth / scale - 24) / 2,
      stage.y + Math.min(stage.height, el.clientHeight / scale - 24) / 2, scale / fit);
  }
  function reveal(p: Placement) {
    if (view.z > 1 && (p.x - 44 < view.x || p.x + 44 > view.x + width / view.z ||
      p.y - 34 < view.y || p.y + 34 > view.y + height / view.z)) frame(p.x, p.y, view.z);
  }

  // Inspector navigation and search select without focusing an SVG symbol.
  // Leave manual pan and zoom alone until the selection changes.
  useLayoutEffect(() => {
    const target = layout.parts.find(p => isSelected(p.id));
    if (target) reveal(target);
  }, [layout, selected]);

  return (
    <div className="cc-schematic">
      <div className="cc-zoom">
        {layout.stages.length > 0 && <select className="plain" aria-label="Focus circuit stage" value=""
          onChange={e => {
            if (e.target.value !== "") focusStage(layout.stages[Number(e.target.value)]);
          }}>
          <option value="">Go to stage</option>
          {layout.stages.map((stage, i) => <option key={i} value={i}>{stage.title}</option>)}
        </select>}
        <button type="button" aria-label="Zoom out" disabled={view.z <= 1} onClick={() => zoom(1 / 1.5)}>−</button>
        <button type="button" onClick={() => frame(0, 0, 1)}>Fit</button>
        <button type="button" aria-label="Zoom in" disabled={view.z >= 64} onClick={() => zoom(1.5)}>+</button>
      </div>
      <div className="cc-drawing">
        <svg ref={canvas} role="group" aria-label="Circuit schematic"
          viewBox={`${view.x} ${view.y} ${width / view.z} ${height / view.z}`}
          preserveAspectRatio={view.z > 1 ? "xMidYMid meet" : "xMidYMin meet"}
          style={{ touchAction: view.z > 1 ? "none" : "auto", cursor: view.z > 1 ? "grab" : "default" }}
          onPointerDown={e => {
            if (!e.isPrimary || e.button !== 0) return;
            drag.current = view.z > 1 ? { x: e.clientX, y: e.clientY,
              scale: e.currentTarget.getScreenCTM()?.a || 1, id: e.pointerId, moved: false } : null;
          }}
          onPointerMove={e => {
            const d = drag.current;
            if (!d || d.id !== e.pointerId) return;
            const dx = e.clientX - d.x, dy = e.clientY - d.y;
            if (!d.moved && Math.hypot(dx, dy) < 4) return;
            e.currentTarget.setPointerCapture(e.pointerId);
            d.moved = true;
            d.x = e.clientX;
            d.y = e.clientY;
            setView(({ x, y, z }) => ({
              x: Math.max(0, Math.min(width - width / z, x - dx / d.scale)),
              y: Math.max(0, Math.min(height - height / z, y - dy / d.scale)), z,
            }));
          }}
          onPointerUp={() => { drag.current = null; }}
          onPointerCancel={() => { drag.current = null; }}
        >
          {layout.stages.map((s, i) => <g className="cc-stage" key={i}>
            <rect x={s.x} y={s.y} width={s.width} height={s.height} rx="10" />
            <text x={s.x + 12} y={s.y + 21}>{s.title}</text>
          </g>)}
          {layout.wires.map(({ net, kind }, i) =>
            <g key={i} data-net={net} data-lit={nets.has(net)} data-kind={kind}>
              <path d={paths[i]}><title>{net}</title></path>
            </g>)}
          {layout.dots.map(({ x, y, net }, i) =>
            <circle key={i} cx={x} cy={y} r="4.2" data-net={net} data-lit={nets.has(net)} />)}
          {layout.flags.map(({ x, y, net, kind, text, align }, i) =>
            <g key={i} data-net={net} data-lit={nets.has(net)} data-kind={kind}>
              {kind === "ground"
                ? <path d={`M${x} ${y}v6m-10 0h20m-16 5h12m-8 5h4`} />
                : <text x={x} y={y} textAnchor={align ?? "middle"}>{text ?? net}</text>}
            </g>)}
          {layout.parts.map(p => {
            const { id, x, y, label, align = "middle", labelWidth = 90 } = p;
            const part = parts.get(id)!;
            const value = part.kind === "jfet" && part.model !== "j113_v1" && labelWidth < 80
              ? (part.model === "jfet_p" ? "P-JFET" : "N-JFET") : partSummary(part);
            const title = [displayId(id), value, ...pinList(part).map(t => t.pin + " / " + t.node)].join(", ");
            const passive = ["resistor", "capacitor", "inductor", "diode"].includes(part.kind);
            const source = part.kind === "voltage_source" || part.kind === "current_source";
            const name = displayId(id) + (isEdited(id) ? " •" : "");
            const transform = `rotate(${p.rotate ?? 0}) scale(${p.flipX ? -1 : 1} ${p.flipY ? -1 : 1})`;
            const targetId = ownerOf?.get(id) ?? id;
            return <g key={id} role="button" tabIndex={0} aria-label={title} aria-pressed={isSelected(id)}
              data-part={id} data-edited={isEdited(id)} transform={`translate(${x} ${y})`}
              onClick={() => select(targetId)} onDoubleClick={() => frame(x, y, Math.max(view.z, width / 420))}
              onFocus={e => { if (e.currentTarget.matches(":focus-visible")) reveal(p); }}
              onKeyDown={e => {
                if (e.key === "Enter" || e.key === " ") { e.preventDefault(); select(targetId); }
              }}>
              <title>{title}</title>
              <g transform={transform}>
                <rect x={passive ? -28 : source ? -20 : -46} y={passive ? -16 : source ? -23 : -36}
                  width={passive ? 56 : source ? 40 : 86} height={passive ? 32 : source ? 46 : 72} rx="6" />
                <path d={shape(part)} />
              </g>
              <text x={label.x - x} y={label.y - y} textAnchor={align}
                textLength={name.length * 8 > labelWidth ? labelWidth : undefined} lengthAdjust="spacingAndGlyphs">{name}</text>
              {!p.hideValue && <text className="cc-symbol-value" x={label.x - x} y={label.y - y + 16}
                textAnchor={align} textLength={value.length * 7.5 > labelWidth ? labelWidth : undefined}
                lengthAdjust="spacingAndGlyphs">{value}</text>}
            </g>;
          })}
        </svg>
      </div>
    </div>
  );
}
