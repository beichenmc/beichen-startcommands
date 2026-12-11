#![forbid(unsafe_code)]
//! `startcommands` — Independent Rust/WASM startup and join command scheduler for BeichenMC.
//!
//! Config (`plugins/startcommands/config.yml`, v3 schema):
//! - `start-commands`: run after boot (`d=<seconds>;<command>` supported).
//! - `join-commands`: run on `PlayerJoin` with `{PLAYER}` substitution and flags
//!   `d=<seconds>;` (delay), `f;` (first join only), `p;` (run as player),
//!   `perm=<node>;` (permission check), `w=<world>;` (world filter).
//! - Performance gate: `PlayerJoin` listener is dynamically muted when `join-commands` is empty.

use std::collections::HashMap;
use std::sync::LazyLock;

use beichen_plugin_bindings::Guest;
use beichen_plugin_bindings::bindings;
use beichen_plugin_bindings::bindings::beichenmc::plugin::commands::{CommandSender, SenderKind};
use beichen_plugin_bindings::bindings::beichenmc::plugin::events::{self, Event, EventKind};
use beichen_plugin_bindings::bindings::beichenmc::plugin::types::{ChatTarget, Priority};
use beichen_plugin_bindings::bindings::beichenmc::plugin::{
    log, player, scheduler, server, storage,
};
use parking_lot::Mutex;
use serde::Deserialize;

const CONFIG_FILE: &str = "config.yml";
const PREFIX: &str = "<gold>[StartCommands]</gold> ";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct Config {
    #[allow(dead_code)]
    config_version: u32,
    start_commands: Vec<String>,
    join_commands: Vec<String>,
}

const DEFAULT_CONFIG: &str = r#"# Startup and join commands configuration
config-version: 3

# Commands executed after server boot. Prefix with `d=<seconds>;` to delay.
# Example: "d=5;say Server ready!"
start-commands: []

# Commands executed when a player joins. Placeholders: {PLAYER}
# Flags before `;`: d=<sec>, f (first join only), p (run as player), perm=<node>, w=<world>
join-commands: []
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedCommand {
    delay_ticks: u32,
    first_join_only: bool,
    as_player: bool,
    perm: Option<String>,
    world: Option<String>,
    command: String,
}

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn render_command(template: &str, player_name: &str, player_uuid: &str) -> String {
    template
        .replace("{PLAYER}", player_name)
        .replace("%player%", player_name)
        .replace("{UUID}", player_uuid)
        .replace("%uuid%", player_uuid)
}

fn parse_entry(raw: &str) -> Option<ParsedCommand> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut delay_ticks = 0u32;
    let mut first_join_only = false;
    let mut as_player = false;
    let mut perm = None;
    let mut world = None;

    let mut rest = trimmed;
    while let Some((prefix, after)) = rest.split_once(';') {
        let p = prefix.trim();
        let consumed = if let Some(v) = strip_prefix_ascii_ci(p, "d=")
            .or_else(|| strip_prefix_ascii_ci(p, "delay="))
        {
            if let Ok(secs) = v.trim().parse::<f64>()
                && secs.is_finite()
                && secs >= 0.0
            {
                delay_ticks = (secs * 20.0).round().clamp(0.0, 20.0 * 86_400.0) as u32;
                true
            } else {
                false
            }
        } else if p.eq_ignore_ascii_case("f") || p.eq_ignore_ascii_case("first") {
            first_join_only = true;
            true
        } else if p.eq_ignore_ascii_case("p") || p.eq_ignore_ascii_case("player") {
            as_player = true;
            true
        } else if let Some(v) = strip_prefix_ascii_ci(p, "perm=") {
            let v = v.trim();
            if !v.is_empty() {
                perm = Some(v.to_string());
                true
            } else {
                false
            }
        } else if let Some(v) = strip_prefix_ascii_ci(p, "w=")
            .or_else(|| strip_prefix_ascii_ci(p, "world="))
        {
            let v = v.trim();
            if !v.is_empty() {
                world = Some(v.to_string());
                true
            } else {
                false
            }
        } else {
            false
        };

        if consumed {
            rest = after.trim_start();
        } else {
            break;
        }
    }

    let cmd = rest.trim().trim_start_matches('/').to_string();
    if cmd.is_empty() {
        return None;
    }
    Some(ParsedCommand {
        delay_ticks,
        first_join_only,
        as_player,
        perm,
        world,
        command: cmd,
    })
}

const PERM_RETRY_DELAY_TICKS: u32 = 10;

enum ScheduledAction {
    Console(String),
    Player {
        uuid: String,
        command: String,
    },
    /// Deferred permission-gated join command retry while async permissions load.
    PermGatedJoin {
        uuid: String,
        perm: String,
        as_player: bool,
        command: String,
        delay_ticks: u32,
    },
}

#[derive(Default)]
struct Runtime {
    start_cmds: Vec<ParsedCommand>,
    join_cmds: Vec<ParsedCommand>,
    pending: HashMap<u32, ScheduledAction>,
    join_handler: u32,
}

static RUNTIME: LazyLock<Mutex<Option<Runtime>>> = LazyLock::new(|| Mutex::new(None));

fn load_config() -> Config {
    let text = match storage::read_config(CONFIG_FILE) {
        Some(t) => t,
        None => {
            let _ = storage::write_file(CONFIG_FILE, DEFAULT_CONFIG.as_bytes());
            DEFAULT_CONFIG.to_string()
        }
    };
    serde_yaml::from_str(&text).unwrap_or_default()
}

fn schedule_action(rt: &mut Runtime, delay_ticks: u32, action: ScheduledAction) {
    let ticks = delay_ticks.max(1);
    let id = scheduler::run_task_later(ticks);
    rt.pending.insert(id, action);
}

fn send_mm(target: &ChatTarget, mm: &str) {
    let json = beichen_plugin_fmt::minimessage_to_json(mm);
    server::send_chat(target, &json);
}

struct StartCommandsPlugin;

impl Guest for StartCommandsPlugin {
    fn on_enable() {
        let cfg = load_config();
        let start_cmds: Vec<ParsedCommand> = cfg
            .start_commands
            .iter()
            .filter_map(|s| parse_entry(s))
            .collect();
        let join_cmds: Vec<ParsedCommand> = cfg
            .join_commands
            .iter()
            .filter_map(|s| parse_entry(s))
            .collect();

        let join_handler = events::register(EventKind::PlayerJoin, Priority::Monitor, false);
        events::set_listening(EventKind::PlayerJoin, !join_cmds.is_empty());

        let start_count = start_cmds.len();
        let join_count = join_cmds.len();
        let mut rt = Runtime {
            start_cmds,
            join_cmds,
            pending: HashMap::new(),
            join_handler,
        };

        // Schedule all startup commands on tick >= 1 (once server finishes boot & tick loop starts).
        let to_schedule: Vec<(u32, String)> = rt
            .start_cmds
            .iter()
            .map(|c| (c.delay_ticks.max(1), c.command.clone()))
            .collect();
        for (ticks, cmd) in to_schedule {
            schedule_action(&mut rt, ticks, ScheduledAction::Console(cmd));
        }

        log::log(
            log::Level::Info,
            &format!("[startcommands] enabled ({start_count} start, {join_count} join commands)"),
        );
        *RUNTIME.lock() = Some(rt);
    }

    fn on_disable() {
        if let Some(mut rt) = RUNTIME.lock().take() {
            for id in rt.pending.keys().copied().collect::<Vec<_>>() {
                scheduler::cancel_task(id);
            }
            rt.pending.clear();
        }
    }

    fn on_event(handler: u32, event: Event) -> Event {
        let Event::PlayerJoin(ref ev) = event else {
            return event;
        };
        let cmds = {
            let guard = RUNTIME.lock();
            let Some(rt) = guard.as_ref() else {
                return event;
            };
            if handler != rt.join_handler || rt.join_cmds.is_empty() {
                return event;
            }
            rt.join_cmds.clone()
        };
        let Some(info) = server::get_player_info(&ev.player) else {
            return event;
        };
        let seen_key = format!("seen.{}", info.uuid);
        let is_first_join = storage::get(&seen_key).is_none();
        if is_first_join {
            storage::set(&seen_key, b"1");
        }

        for entry in cmds {
            if entry.first_join_only && !is_first_join {
                continue;
            }
            if let Some(ref w) = entry.world
                && !info.world.eq_ignore_ascii_case(w)
                && !info
                    .world
                    .strip_prefix("minecraft:")
                    .is_some_and(|s| s.eq_ignore_ascii_case(w))
            {
                continue;
            }
            let rendered = render_command(&entry.command, &info.name, &info.uuid);
            if let Some(ref node) = entry.perm
                && !player::has_permission(&info.uuid, node)
            {
                // Defer briefly so first-time joins waiting on async permissions are not dropped.
                let id = scheduler::run_task_later(PERM_RETRY_DELAY_TICKS);
                if let Some(rt) = RUNTIME.lock().as_mut() {
                    rt.pending.insert(
                        id,
                        ScheduledAction::PermGatedJoin {
                            uuid: info.uuid.clone(),
                            perm: node.clone(),
                            as_player: entry.as_player,
                            command: rendered,
                            delay_ticks: entry.delay_ticks,
                        },
                    );
                }
                continue;
            }
            let act = if entry.as_player {
                ScheduledAction::Player {
                    uuid: info.uuid.clone(),
                    command: rendered,
                }
            } else {
                ScheduledAction::Console(rendered)
            };
            if entry.delay_ticks == 0 {
                match act {
                    ScheduledAction::Console(c) => {
                        server::run_command_as_console(&c);
                    }
                    ScheduledAction::Player { uuid, command } => {
                        let _ = player::perform_command(&uuid, &command);
                    }
                    ScheduledAction::PermGatedJoin { .. } => {}
                }
            } else {
                let id = scheduler::run_task_later(entry.delay_ticks.max(1));
                if let Some(rt) = RUNTIME.lock().as_mut() {
                    rt.pending.insert(id, act);
                }
            }
        }
        event
    }

    fn on_command(sender: CommandSender, label: String, args: Vec<String>) -> bool {
        if !label.eq_ignore_ascii_case("ajstartcommands") {
            return false;
        }
        let target = match sender.kind {
            SenderKind::Console => ChatTarget::Console,
            SenderKind::Player => ChatTarget::Player(
                sender
                    .player
                    .clone()
                    .unwrap_or_else(|| sender.name.clone()),
            ),
        };
        if sender.kind == SenderKind::Player {
            let uid = sender.player.as_deref().unwrap_or("");
            if !player::has_permission(uid, "ajstartcommands.reload")
                && !server::get_player_info(uid).is_some_and(|p| p.op)
            {
                send_mm(&target, &format!("{PREFIX}<red>No permission.</red>"));
                return true;
            }
        }
        let sub = args
            .first()
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if sub == "reload" {
            let cfg = load_config();
            let start_cmds: Vec<ParsedCommand> = cfg
                .start_commands
                .iter()
                .filter_map(|s| parse_entry(s))
                .collect();
            let join_cmds: Vec<ParsedCommand> = cfg
                .join_commands
                .iter()
                .filter_map(|s| parse_entry(s))
                .collect();
            let sc = start_cmds.len();
            let jc = join_cmds.len();
            events::set_listening(EventKind::PlayerJoin, !join_cmds.is_empty());
            if let Some(rt) = RUNTIME.lock().as_mut() {
                rt.start_cmds = start_cmds;
                rt.join_cmds = join_cmds;
            }
            send_mm(
                &target,
                &format!("{PREFIX}<green>Reloaded ({sc} start, {jc} join commands).</green>"),
            );
        } else {
            send_mm(
                &target,
                &format!("{PREFIX}<gray>Usage: /ajstartcommands reload</gray>"),
            );
        }
        true
    }

    fn on_tab_complete(_sender: CommandSender, label: String, args: Vec<String>) -> Vec<String> {
        if label.eq_ignore_ascii_case("ajstartcommands") && args.len() <= 1 {
            vec!["reload".to_string()]
        } else {
            Vec::new()
        }
    }

    fn on_task(task_id: u32) {
        let act = RUNTIME
            .lock()
            .as_mut()
            .and_then(|rt| rt.pending.remove(&task_id));
        if let Some(act) = act {
            match act {
                ScheduledAction::Console(cmd) => {
                    server::run_command_as_console(&cmd);
                }
                ScheduledAction::Player { uuid, command } => {
                    if server::get_player_info(&uuid).is_some() {
                        let _ = player::perform_command(&uuid, &command);
                    }
                }
                ScheduledAction::PermGatedJoin {
                    uuid,
                    perm,
                    as_player,
                    command,
                    delay_ticks,
                } => {
                    if server::get_player_info(&uuid).is_none()
                        || !player::has_permission(&uuid, &perm)
                    {
                        return;
                    }
                    let remaining = delay_ticks.saturating_sub(PERM_RETRY_DELAY_TICKS);
                    let next = if as_player {
                        ScheduledAction::Player { uuid, command }
                    } else {
                        ScheduledAction::Console(command)
                    };
                    if remaining == 0 {
                        match next {
                            ScheduledAction::Console(c) => {
                                server::run_command_as_console(&c);
                            }
                            ScheduledAction::Player { uuid, command } => {
                                let _ = player::perform_command(&uuid, &command);
                            }
                            ScheduledAction::PermGatedJoin { .. } => {}
                        }
                    } else {
                        let id = scheduler::run_task_later(remaining);
                        if let Some(rt) = RUNTIME.lock().as_mut() {
                            rt.pending.insert(id, next);
                        }
                    }
                }
            }
        }
    }
}

bindings::export!(StartCommandsPlugin with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_delay_and_join_flags() {
        let a = parse_entry("d=5;say hello world").unwrap();
        assert_eq!(a.delay_ticks, 100);
        assert!(!a.first_join_only);
        assert_eq!(a.command, "say hello world");

        let b = parse_entry("f;p;d=2.5;perm=vip.join;w=overworld;/kit starter {PLAYER}").unwrap();
        assert_eq!(b.delay_ticks, 50);
        assert!(b.first_join_only);
        assert!(b.as_player);
        assert_eq!(b.perm.as_deref(), Some("vip.join"));
        assert_eq!(b.world.as_deref(), Some("overworld"));
        assert_eq!(b.command, "kit starter {PLAYER}");
    }

    #[test]
    fn parses_case_insensitive_flags_and_rejects_empty_or_invalid() {
        let c = parse_entry("F;P;DELAY=1.5;PERM=rank.vip;WORLD=the_nether;say hi").unwrap();
        assert_eq!(c.delay_ticks, 30);
        assert!(c.first_join_only);
        assert!(c.as_player);
        assert_eq!(c.perm.as_deref(), Some("rank.vip"));
        assert_eq!(c.world.as_deref(), Some("the_nether"));
        assert_eq!(c.command, "say hi");

        assert!(parse_entry("").is_none());
        assert!(parse_entry("   ").is_none());
        assert!(parse_entry("d=5;/").is_none());

        // Negative or non-numeric delay is not consumed as a flag.
        let neg = parse_entry("d=-1;say raw").unwrap();
        assert_eq!(neg.delay_ticks, 0);
        assert_eq!(neg.command, "d=-1;say raw");
    }

    #[test]
    fn renders_player_and_uuid_placeholders() {
        assert_eq!(
            render_command("give {PLAYER} apple %player% {UUID} %uuid%", "Steve", "u-123"),
            "give Steve apple Steve u-123 u-123"
        );
    }
}
