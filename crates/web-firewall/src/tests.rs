use super::*;
use std::collections::HashMap;

#[test]
fn only_open_or_close_and_a_plain_port_in_range_are_taken() {
    assert_eq!(parse_args(&["open", "7380"]), Some((Action::Open, 7380)));
    assert_eq!(
        parse_args(&["close", "65535"]),
        Some((Action::Close, 65535))
    );
    assert_eq!(parse_args(&["open", "1024"]), Some((Action::Open, 1024)));
    for bad in [
        &[][..],
        &["open"][..],
        &["open", "7380", "x"][..],
        &["OPEN", "7380"][..],
        &["add", "7380"][..],
        &["open", "1023"][..],
        &["open", "65536"][..],
        &["open", "0"][..],
        &["open", "07380"][..],
        &["open", "+7380"][..],
        &["open", "-7380"][..],
        &["open", " 7380"][..],
        &["open", "7380 "][..],
        &["open", "7380/tcp"][..],
        &["open", "0x1cd4"][..],
        &["open", ""][..],
        &["open", "١٢٣٤"][..],
        &["--", "open", "7380"][..],
    ] {
        assert_eq!(parse_args(bad), None, "{bad:?}");
    }
}

#[cfg(unix)]
#[test]
fn arguments_that_are_not_text_are_refused() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let args = [OsString::from("open"), OsString::from_vec(vec![0x37, 0xff])];
    assert_eq!(parse_args(&args), None);
}

/// A firewall as root sees it: canned results by command line (anything
/// else succeeds with no output), programs that are installed, and
/// every command run.
struct Root {
    replies: HashMap<String, Ran>,
    installed: Vec<Kind>,
    ran: Vec<String>,
}

fn ran(code: i32, stdout: &str) -> Ran {
    Ran {
        code: Some(code),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

impl Root {
    fn firewalld(now: bool, kept: bool) -> Self {
        let answer = |open: bool| {
            if open {
                ran(0, "yes\n")
            } else {
                ran(1, "no\n")
            }
        };
        let mut replies = HashMap::new();
        replies.insert("firewall-cmd --state".into(), ran(0, "running\n"));
        replies.insert("firewall-cmd --query-port=7380/tcp".into(), answer(now));
        replies.insert(
            "firewall-cmd --permanent --query-port=7380/tcp".into(),
            answer(kept),
        );
        Root {
            replies,
            installed: vec![Kind::Firewalld, Kind::Ufw],
            ran: Vec::new(),
        }
    }

    fn ufw() -> Self {
        let mut replies = HashMap::new();
        replies.insert("firewall-cmd --state".into(), ran(252, "not running\n"));
        replies.insert(
            "ufw status".into(),
            ran(0, "Status: active\n\nTo   Action  From\n"),
        );
        Root {
            replies,
            installed: vec![Kind::Firewalld, Kind::Ufw],
            ran: Vec::new(),
        }
    }

    fn apply(&mut self, action: Action) -> Outcome {
        apply(action, 7380, &mut |kind, args| {
            if !self.installed.contains(&kind) {
                return None;
            }
            let cmd = shown(kind, args);
            self.ran.push(cmd.clone());
            Some(
                self.replies
                    .get(&cmd)
                    .cloned()
                    .unwrap_or_else(|| ran(0, "")),
            )
        })
    }

    /// The commands that change something.
    fn changes(&self) -> Vec<&str> {
        self.ran
            .iter()
            .map(String::as_str)
            .filter(|c| !c.contains("--state") && !c.contains("query") && *c != "ufw status")
            .collect()
    }
}

const ADD_NOW: &str = "firewall-cmd --add-port=7380/tcp";
const ADD_KEPT: &str = "firewall-cmd --permanent --add-port=7380/tcp";
const REMOVE_NOW: &str = "firewall-cmd --remove-port=7380/tcp";
const REMOVE_KEPT: &str = "firewall-cmd --permanent --remove-port=7380/tcp";

#[test]
fn firewalld_changes_only_the_rules_that_differ() {
    // (running open, saved open) -> what open and close run.
    type Case = (
        (bool, bool),
        &'static [&'static str],
        &'static [&'static str],
    );
    let cases: [Case; 4] = [
        ((false, false), &[ADD_NOW, ADD_KEPT], &[]),
        ((true, false), &[ADD_KEPT], &[REMOVE_NOW]),
        ((false, true), &[ADD_NOW], &[REMOVE_KEPT]),
        ((true, true), &[], &[REMOVE_NOW, REMOVE_KEPT]),
    ];
    for ((now, kept), opens, closes) in cases {
        for (action, want) in [(Action::Open, opens), (Action::Close, closes)] {
            let mut root = Root::firewalld(now, kept);
            let out = root.apply(action);
            assert_eq!(root.changes(), want, "{now} {kept} {action:?}");
            // Both rules are asked for first, before any change.
            assert_eq!(
                &root.ran[..3],
                [
                    "firewall-cmd --state",
                    "firewall-cmd --query-port=7380/tcp",
                    "firewall-cmd --permanent --query-port=7380/tcp"
                ]
            );
            let open = Some(action == Action::Open);
            assert_eq!(
                out,
                Outcome {
                    firewall: Some(Kind::Firewalld),
                    now: open,
                    kept: open,
                    changed: want
                        .iter()
                        .map(|c| if c.contains("permanent") {
                            Part::Kept
                        } else {
                            Part::Now
                        })
                        .collect(),
                    error: None,
                }
            );
            assert!(!root.ran.iter().any(|c| c.contains("reload")));
        }
    }
}

#[test]
fn a_failure_stops_the_run_and_says_what_changed() {
    // The saved rule cannot be added: the running one is in.
    let mut root = Root::firewalld(false, false);
    root.replies.insert(
        ADD_KEPT.into(),
        Ran {
            code: Some(1),
            stdout: String::new(),
            stderr: "Error: something\n".into(),
        },
    );
    let out = root.apply(Action::Open);
    assert_eq!(out.changed, [Part::Now]);
    assert_eq!((out.now, out.kept), (Some(true), Some(false)));
    assert_eq!(
        out.error.as_deref(),
        Some("`firewall-cmd --permanent --add-port=7380/tcp` failed (Error: something)")
    );
    assert_eq!(
        out.to_json(Action::Open, 7380),
        "{\"firewall\":\"firewalld\",\"action\":\"open\",\"port\":7380,\"now\":true,\
         \"kept\":false,\"changed\":[\"now\"],\"error\":\"`firewall-cmd --permanent \
         --add-port=7380/tcp` failed (Error: something)\"}"
    );

    // A query without an answer: nothing is changed, the rest unknown.
    let mut root = Root::firewalld(true, true);
    root.replies.insert(
        "firewall-cmd --permanent --query-port=7380/tcp".into(),
        ran(2, ""),
    );
    let out = root.apply(Action::Close);
    assert!(root.changes().is_empty());
    assert_eq!((out.now, out.kept), (Some(true), None));
    assert!(out.changed.is_empty());
    assert!(out.error.unwrap().ends_with("failed (exit code 2)"));
}

#[test]
fn ufw_runs_one_command_and_reads_its_answer() {
    for (action, cmd, said, changed) in [
        (
            Action::Open,
            "ufw allow 7380/tcp",
            "Rule added\nRule added (v6)\n",
            true,
        ),
        (
            Action::Open,
            "ufw allow 7380/tcp",
            "Skipping adding existing rule\nSkipping adding existing rule (v6)\n",
            false,
        ),
        (
            Action::Close,
            "ufw delete allow 7380/tcp",
            "Rule deleted\n",
            true,
        ),
        (
            Action::Close,
            "ufw delete allow 7380/tcp",
            "Could not delete non-existent rule\n",
            false,
        ),
    ] {
        let mut root = Root::ufw();
        root.replies.insert(cmd.into(), ran(0, said));
        let out = root.apply(action);
        assert_eq!(root.changes(), [cmd]);
        assert_eq!(out.firewall, Some(Kind::Ufw));
        assert_eq!(out.changed.is_empty(), !changed, "{said}");
        let open = if said.contains("non-existent") {
            None
        } else {
            Some(action == Action::Open)
        };
        assert_eq!((out.now, out.kept, out.error), (open, open, None));
    }

    let mut root = Root::ufw();
    root.replies.insert(
        "ufw allow 7380/tcp".into(),
        Ran {
            code: Some(1),
            stdout: String::new(),
            stderr: "ERROR: Couldn't determine iptables version\n".into(),
        },
    );
    let out = root.apply(Action::Open);
    assert_eq!((out.now, out.kept), (None, None));
    assert_eq!(
        out.error.as_deref(),
        Some("`ufw allow 7380/tcp` failed (ERROR: Couldn't determine iptables version)")
    );
}

#[test]
fn without_a_running_firewall_nothing_is_changed() {
    // firewalld installed but stopped, ufw inactive.
    let mut root = Root::ufw();
    root.replies
        .insert("ufw status".into(), ran(0, "Status: inactive\n"));
    let out = root.apply(Action::Open);
    assert_eq!(out, Outcome::default());
    assert_eq!(root.ran, ["firewall-cmd --state", "ufw status"]);
    assert_eq!(
        out.to_json(Action::Open, 7380),
        "{\"firewall\":null,\"action\":\"open\",\"port\":7380,\"now\":null,\"kept\":null,\
         \"changed\":[],\"error\":null}"
    );

    // Neither program installed.
    let mut root = Root::firewalld(false, false);
    root.installed.clear();
    assert_eq!(root.apply(Action::Close), Outcome::default());
    assert!(root.ran.is_empty());

    // Only ufw installed, and active.
    let mut root = Root::ufw();
    root.installed = vec![Kind::Ufw];
    let out = root.apply(Action::Open);
    assert_eq!(out.firewall, Some(Kind::Ufw));
    assert_eq!(root.ran, ["ufw status", "ufw allow 7380/tcp"]);
}

#[test]
fn errors_are_escaped_in_the_json_line() {
    assert_eq!(json_string("a\"b\\c\nd\u{1}"), r#""a\"b\\c\u000ad\u0001""#);
}
