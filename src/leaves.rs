//! The commands of `pm`: their paths, arguments and handlers, and the usage text.

use std::path::Path;

use crate::campaign::Campaign;
use crate::cli::Args;
use crate::commands as c;
use crate::decisions as d;
use crate::multi as m;
use crate::paths::Paths;
use crate::watch;

pub(crate) type Handler = fn(&mut Campaign, &Args) -> c::Out;
pub(crate) type MultiHandler = fn(&Path, &str, &Paths, &Args) -> c::Out;

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Value,
    Multi,
    Flag,
}

#[derive(Clone, Copy)]
pub(crate) struct Opt {
    pub(crate) name: &'static str,
    pub(crate) kind: Kind,
    pub(crate) required: bool,
    pub(crate) choices: Option<&'static [&'static str]>,
    pub(crate) float: bool,
    pub(crate) int: bool,
}

const fn value(name: &'static str) -> Opt {
    Opt {
        name,
        kind: Kind::Value,
        required: false,
        choices: None,
        float: false,
        int: false,
    }
}

const fn multi(name: &'static str, required: bool) -> Opt {
    Opt {
        name,
        kind: Kind::Multi,
        required,
        choices: None,
        float: false,
        int: false,
    }
}

const fn required(name: &'static str) -> Opt {
    Opt {
        name,
        kind: Kind::Value,
        required: true,
        choices: None,
        float: false,
        int: false,
    }
}

const fn flag(name: &'static str) -> Opt {
    Opt {
        name,
        kind: Kind::Flag,
        required: false,
        choices: None,
        float: false,
        int: false,
    }
}

const fn choice(name: &'static str, choices: &'static [&'static str], required: bool) -> Opt {
    Opt {
        name,
        kind: Kind::Value,
        required,
        choices: Some(choices),
        float: false,
        int: false,
    }
}

const fn float(name: &'static str) -> Opt {
    Opt {
        name,
        kind: Kind::Value,
        required: false,
        choices: None,
        float: true,
        int: false,
    }
}

const fn int_opt(name: &'static str) -> Opt {
    Opt {
        name,
        kind: Kind::Value,
        required: false,
        choices: None,
        float: false,
        int: true,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Special {
    None,
    StopHook,
    PostToolHook,
    PreToolHook,
    Init,
    Resume,
    /// `watch tick` and `watch alert`, which a timer calls while ACTIVE may be empty.
    Scheduled,
    /// `watch overview`: summarizes all active campaigns without opening a single instance.
    WatchOverview,
    /// `session`, `resource`, `coord` multi-campaign commands.
    Multi,
}

pub(crate) struct Leaf {
    pub(crate) path: &'static [&'static str],
    pub(crate) positionals: &'static [&'static str],
    pub(crate) optional_positional: Option<(&'static str, Option<&'static [&'static str]>)>,
    pub(crate) options: &'static [Opt],
    pub(crate) handler: Option<Handler>,
    pub(crate) multi_handler: Option<MultiHandler>,
    pub(crate) special: Special,
}

const fn leaf(
    path: &'static [&'static str],
    positionals: &'static [&'static str],
    options: &'static [Opt],
    handler: Handler,
) -> Leaf {
    Leaf {
        path,
        positionals,
        optional_positional: None,
        options,
        handler: Some(handler),
        multi_handler: None,
        special: Special::None,
    }
}

const fn special(
    path: &'static [&'static str],
    positionals: &'static [&'static str],
    options: &'static [Opt],
    special: Special,
) -> Leaf {
    Leaf {
        path,
        positionals,
        optional_positional: None,
        options,
        handler: None,
        multi_handler: None,
        special,
    }
}

const fn multi_leaf(
    path: &'static [&'static str],
    positionals: &'static [&'static str],
    optional_positional: Option<(&'static str, Option<&'static [&'static str]>)>,
    options: &'static [Opt],
    handler: MultiHandler,
) -> Leaf {
    Leaf {
        path,
        positionals,
        optional_positional,
        options,
        handler: None,
        multi_handler: Some(handler),
        special: Special::Multi,
    }
}

const BRIEFING: &[&str] = &["true", "false"];
const HOOK_HARNESS: &[&str] = &["claude", "codex", "agy"];
const HANDOVER_SUBACTION: &[&str] = &["request", "complete"];
const HANDOVER_MODE: &[&str] = &["auto", "dead", "live"];
const COORD_KINDS: &[&str] = &[
    "conflict",
    "yield",
    "preempt",
    "handover-request",
    "decision",
];
const CELL_CHANGES: &[&str] = &["ask", "auto"];
const WORKER_PERMISSIONS: &[&str] = &[
    "read-only",
    "workspace-write",
    "danger-full-access",
    "default",
    "acceptEdits",
    "auto",
    "bypassPermissions",
];
const INIT_HARNESS: &[&str] = &["claude", "codex", "agy", "both", "all"];

pub(crate) static LEAVES: &[Leaf] = &[
    leaf(
        &["open"],
        &[],
        &[
            choice("--briefing-on-phase", BRIEFING, false),
            float("--briefing-every-hours"),
            float("--briefing-every-minutes"),
            choice("--harness", HOOK_HARNESS, false),
            value("--session"),
            int_opt("--pid"),
        ],
        c::cmd_open,
    ),
    leaf(&["close"], &[], &[value("--reason")], c::cmd_close),
    leaf(
        &["briefing", "set"],
        &[],
        &[
            float("--every-minutes"),
            choice("--on-phase", BRIEFING, false),
            required("--ref"),
        ],
        d::cmd_briefing_set,
    ),
    leaf(
        &["policy", "set"],
        &[],
        &[
            choice("--cell-changes", CELL_CHANGES, false),
            choice("--worker-permission", WORKER_PERMISSIONS, false),
            required("--ref"),
        ],
        d::cmd_policy_set,
    ),
    leaf(
        &["approval", "add"],
        &[],
        &[
            required("--kinds"),
            multi("--cell", true),
            required("--ref"),
        ],
        d::cmd_approval_add,
    ),
    leaf(
        &["approval", "revoke"],
        &["id"],
        &[required("--reason")],
        d::cmd_approval_revoke,
    ),
    leaf(&["pause"], &[], &[required("--reason")], c::cmd_pause),
    special(
        &["resume"],
        &["instance"],
        &[required("--reason")],
        Special::Resume,
    ),
    leaf(&["status"], &[], &[flag("--all")], crate::status_cmd),
    leaf(&["metrics"], &[], &[], crate::metrics_cmd),
    leaf(&["brief"], &[], &[value("--done")], c::cmd_brief),
    leaf(&["event"], &["json"], &[], c::cmd_event),
    leaf(
        &["phase", "start"],
        &["cell", "phase"],
        &[],
        c::cmd_phase_start,
    ),
    leaf(
        &["phase", "close"],
        &["cell", "phase"],
        &[int_opt("--attempt")],
        c::cmd_phase_close,
    ),
    leaf(
        &["phase", "retry"],
        &["cell", "phase"],
        &[],
        c::cmd_phase_retry,
    ),
    leaf(
        &["gate", "run"],
        &["group"],
        &[value("--force"), value("--reason")],
        c::cmd_gate_run,
    ),
    leaf(
        &["gate", "reopen"],
        &["group"],
        &[required("--reason")],
        c::cmd_gate_reopen,
    ),
    leaf(
        &["final", "run"],
        &[],
        &[value("--force"), value("--reason")],
        c::cmd_final_run,
    ),
    leaf(
        &["check", "invalidate"],
        &["check"],
        &[required("--reason")],
        c::cmd_check_invalidate,
    ),
    leaf(
        &["check", "run"],
        &["check"],
        &[required("--explore"), required("--target")],
        c::cmd_check_run,
    ),
    leaf(
        &["explore", "open"],
        &[],
        &[required("--cell"), required("--reason")],
        c::cmd_explore_open,
    ),
    leaf(
        &["explore", "close"],
        &["id"],
        &[required("--selected"), required("--ref"), value("--note")],
        c::cmd_explore_close,
    ),
    leaf(
        &["cell", "add"],
        &["spec"],
        &[value("--ref")],
        c::cmd_cell_add,
    ),
    leaf(
        &["cell", "cancel"],
        &["cell"],
        &[required("--reason"), value("--ref")],
        c::cmd_cell_cancel,
    ),
    leaf(
        &["cell", "move"],
        &["cell", "group"],
        &[required("--reason"), value("--checks")],
        c::cmd_cell_move,
    ),
    leaf(
        &["cell", "reopen"],
        &["cell"],
        &[required("--reason")],
        c::cmd_cell_reopen,
    ),
    leaf(
        &["cell", "stop"],
        &["cell"],
        &[required("--reason")],
        c::cmd_cell_stop,
    ),
    leaf(
        &["cell", "resume"],
        &["cell"],
        &[value("--ref")],
        c::cmd_cell_resume,
    ),
    leaf(
        &["cell", "close"],
        &["cell"],
        &[value("--accept-ref")],
        c::cmd_cell_close,
    ),
    leaf(
        &["review", "record"],
        &["cell", "review"],
        &[],
        c::cmd_review_record,
    ),
    leaf(
        &["hitl", "open"],
        &[],
        &[
            required("--kind"),
            required("--question"),
            value("--cell"),
            value("--group"),
            flag("--final"),
        ],
        c::cmd_hitl_open,
    ),
    leaf(
        &["hitl", "answer"],
        &["id"],
        &[value("--ref"), flag("--allow")],
        c::cmd_hitl_answer,
    ),
    leaf(&["monitor", "reset"], &[], &[], c::cmd_monitor_reset),
    leaf(
        &["type", "set"],
        &["cell", "type"],
        &[required("--reason")],
        crate::verify::cmd_type_set,
    ),
    leaf(
        &["type", "backfill"],
        &[],
        &[flag("--apply")],
        crate::verify::cmd_type_backfill,
    ),
    leaf(
        &["verify", "plan"],
        &["cell"],
        &[
            flag("--full"),
            value("--reason"),
            value("--overlay-ref"),
            value("--source-commit"),
            value("--harness-commit"),
        ],
        crate::verify::cmd_verify_plan,
    ),
    leaf(
        &["verify", "close"],
        &["cell"],
        &[
            value("--out"),
            required("--ref"),
            int_opt("--plan"),
            value("--manifest"),
            value("--manifest-root"),
            value("--stats"),
            flag("--allow-extra"),
        ],
        crate::verify::cmd_verify_close,
    ),
    leaf(
        &["index", "rebuild"],
        &[],
        &[],
        crate::verify::cmd_index_rebuild,
    ),
    leaf(
        &["history"],
        &[],
        &[required("--item"), multi("--axis", false), value("--cell")],
        crate::verify::cmd_history,
    ),
    leaf(
        &["receipts", "import"],
        &["cell"],
        &[
            required("--out"),
            required("--ref"),
            value("--source-commit"),
            value("--harness-commit"),
            value("--manifest"),
            value("--manifest-root"),
        ],
        crate::verify::cmd_receipts_import,
    ),
    special(
        &["stop-hook"],
        &[],
        &[choice("--harness", HOOK_HARNESS, true)],
        Special::StopHook,
    ),
    special(
        &["post-tool-hook"],
        &[],
        &[choice("--harness", HOOK_HARNESS, true)],
        Special::PostToolHook,
    ),
    special(
        &["pre-tool-hook"],
        &[],
        &[choice("--harness", HOOK_HARNESS, true)],
        Special::PreToolHook,
    ),
    special(
        &["init"],
        &[],
        &[choice("--harness", INIT_HARNESS, false), flag("--apply")],
        Special::Init,
    ),
    multi_leaf(
        &["session", "bind"],
        &[],
        None,
        &[
            value("--instance"),
            choice("--harness", HOOK_HARNESS, true),
            value("--session"),
            int_opt("--pid"),
        ],
        m::cmd_session_bind,
    ),
    multi_leaf(
        &["session", "unbind"],
        &[],
        None,
        &[value("--instance")],
        m::cmd_session_unbind,
    ),
    multi_leaf(&["session", "list"], &[], None, &[], m::cmd_session_list),
    multi_leaf(
        &["session", "bind-delegate"],
        &[],
        None,
        &[
            value("--instance"),
            choice("--harness", HOOK_HARNESS, true),
            required("--session"),
        ],
        m::cmd_session_bind_delegate,
    ),
    multi_leaf(
        &["session", "yield"],
        &[],
        None,
        &[
            value("--instance"),
            choice("--harness", HOOK_HARNESS, true),
            value("--session"),
        ],
        m::cmd_session_yield,
    ),
    multi_leaf(
        &["session", "handover"],
        &[],
        Some(("subaction", Some(HANDOVER_SUBACTION))),
        &[
            value("--instance"),
            choice("--harness", HOOK_HARNESS, true),
            value("--session"),
            value("--ref"),
            choice("--mode", HANDOVER_MODE, false),
            int_opt("--pid"),
        ],
        m::cmd_session_handover,
    ),
    multi_leaf(
        &["resource", "lease"],
        &["resource"],
        None,
        &[
            value("--instance"),
            required("--cell"),
            float("--ttl-seconds"),
            float("--ttl-minutes"),
            int_opt("--pid"),
            value("--unit"),
            value("--remote-ref"),
            int_opt("--priority"),
        ],
        m::cmd_resource_lease,
    ),
    multi_leaf(
        &["resource", "heartbeat"],
        &["resource"],
        None,
        &[
            value("--instance"),
            float("--ttl-seconds"),
            float("--ttl-minutes"),
        ],
        m::cmd_resource_heartbeat,
    ),
    multi_leaf(
        &["resource", "release"],
        &["resource"],
        None,
        &[value("--instance"), value("--reason"), value("--force-ref")],
        m::cmd_resource_release,
    ),
    multi_leaf(
        &["resource", "yield"],
        &["resource"],
        None,
        &[
            value("--instance"),
            required("--to"),
            required("--reason"),
            value("--ref"),
        ],
        m::cmd_resource_yield,
    ),
    multi_leaf(&["resource", "list"], &[], None, &[], m::cmd_resource_list),
    multi_leaf(
        &["resource", "status"],
        &[],
        Some(("resource", None)),
        &[],
        m::cmd_resource_status,
    ),
    multi_leaf(
        &["coord", "add"],
        &[],
        None,
        &[
            value("--instance"),
            required("--to"),
            choice("--kind", COORD_KINDS, true),
            required("--text"),
            value("--ref"),
        ],
        m::cmd_coord_add,
    ),
    multi_leaf(
        &["coord", "ack"],
        &["id"],
        None,
        &[value("--instance")],
        m::cmd_coord_ack,
    ),
    multi_leaf(
        &["coord", "list"],
        &[],
        None,
        &[
            value("--campaign"),
            choice("--kind", COORD_KINDS, false),
            flag("--unacked"),
        ],
        m::cmd_coord_list,
    ),
    leaf(
        &["watch", "bind"],
        &[],
        &[
            choice("--harness", &watch::HARNESSES, true),
            value("--session"),
            int_opt("--pid"),
        ],
        watch::commands::cmd_bind,
    ),
    special(
        &["watch", "tick"],
        &[],
        &[flag("--dry-run"), value("--instance")],
        Special::Scheduled,
    ),
    leaf(
        &["watch", "claim"],
        &["tick"],
        &[],
        watch::commands::cmd_claim,
    ),
    leaf(
        &["watch", "listen"],
        &[],
        &[float("--timeout-s")],
        watch::commands::cmd_listen,
    ),
    leaf(
        &["watch", "wait"],
        &[],
        &[
            required("--until"),
            required("--reason"),
            value("--cell"),
            int_opt("--pid"),
            value("--unit"),
        ],
        watch::commands::cmd_wait,
    ),
    leaf(
        &["watch", "pause"],
        &[],
        &[required("--reason")],
        watch::commands::cmd_pause,
    ),
    leaf(
        &["watch", "resume"],
        &[],
        &[required("--reason")],
        watch::commands::cmd_resume,
    ),
    leaf(
        &["watch", "install"],
        &[],
        &[flag("--apply")],
        watch::units::cmd_install,
    ),
    leaf(
        &["watch", "uninstall"],
        &[],
        &[flag("--apply")],
        watch::units::cmd_uninstall,
    ),
    leaf(&["watch", "doctor"], &[], &[], watch::report::cmd_doctor),
    special(
        &["watch", "alert"],
        &[],
        &[value("--instance")],
        Special::Scheduled,
    ),
    special(&["watch", "overview"], &[], &[], Special::WatchOverview),
];

pub(crate) const USAGE: &str = "\
progress-monitor executor for a two-layer campaign.

Usage: pm [--campaigns <dir>] [--instance <name>] [--executor <who>] <command> ...
       pm init [--harness claude|codex|agy|both|all] [--apply]   lay campaigns/ and the hooks

Commands:
  open [--briefing-on-phase true|false] [--briefing-every-hours H] [--briefing-every-minutes M] [--harness claude|codex|agy] [--session <id>] [--pid <n>]
  close [--reason <why>]
  briefing set [--every-minutes M] [--on-phase true|false] --ref <r>
  policy set [--cell-changes ask|auto] [--worker-permission <p>] --ref <r>
  approval add --kinds a,b --cell <c>... --ref <r> | approval revoke <id> --reason <why>
  pause --reason <why> | resume <name> --reason <why>
  status [--all] | metrics | brief [--done <path>] | event <json>
  phase start|retry <cell> <phase> | phase close <cell> <phase> [--attempt <n>]
  gate run <group> [--force <check> --reason <why>] | gate reopen <group> --reason <why>
  final run [--force <check> --reason <why>]
  check invalidate <check> --reason <why> | check run <check> --explore <id> --target <dir>
  explore open --cell <cell> --reason <why> | explore close <id> --selected <x> --ref <r> [--note <n>]
  cell add <spec.json> [--ref <r>] | cell cancel <cell> --reason <why> [--ref <r>]
  cell reopen|stop <cell> --reason <why>
  cell move <cell> <group> --reason <why> [--checks a,b] | cell resume <cell> --ref <r>
  cell close <cell> [--accept-ref <r>]
  review record <cell> <review.json>
  hitl open --kind <k> --question <q> (--cell <c> | --group <g> | --final)
  hitl answer <id> --ref <r> [--allow]
  monitor reset
  type set <cell> <type> --reason <why> | type backfill [--apply]
  verify plan <cell> [--full --reason <why>] [--overlay-ref <p>] [--source-commit <r>] [--harness-commit <r>]
  verify close <cell> [--out <dir>] --ref <r> [--plan <n>] [--manifest <m> [--manifest-root <d>]] [--stats <j>] [--allow-extra]
  index rebuild | history --item <id> [--axis k=v]... [--cell <c>]
  receipts import <cell> --out <dir> --ref <r> [--source-commit <r>] [--harness-commit <r>] [--manifest <m> [--manifest-root <d>]]
  session bind|unbind|list|bind-delegate|yield|handover ...
  resource lease|heartbeat|release|yield|list|status ...
  coord add|ack|list ...
  watch bind --harness codex|claude|agy [--session <id>] [--pid <n>]
  watch tick [--dry-run] [--instance <name>] | watch alert [--instance <name>] | watch overview
  watch claim <tick> | watch listen [--timeout-s <n>]
  watch wait (--pid <n> | --unit <name>) --until <iso time> --reason <why> [--cell <c>]
  watch pause|resume --reason <why> | watch install|uninstall [--apply] | watch doctor
  stop-hook --harness claude|codex|agy | post-tool-hook --harness claude|codex|agy | pre-tool-hook --harness claude|codex|agy
  init [--harness claude|codex|agy|both|all] [--apply]

Exit codes: 0 ok, 1 a check failed or the request was refused, 2 usage or
unreadable input. `stop-hook`, `post-tool-hook`, and `pre-tool-hook` always exit 0.
";
