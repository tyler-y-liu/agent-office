//! agent-office: pixtuoid's pixel office in an always-on-top window, with
//! every agent's task in one line over its head and in a panel beside it.

mod atomic;
mod claude_cli;
mod claude_state;
mod codex;
mod control;
mod core;
mod cursor;
mod desktop;
mod doctor;
mod dsh;
mod dsh_bridge;
mod dsh_roles;
mod events;
mod floating;
mod fun;
mod gate;
mod hook;
mod i18n;
mod jump;
mod notify;
mod panel;
mod pipeline;
mod remote;
mod report;
mod roles;
mod store;
mod tasks;
mod text;
mod timer;

use anyhow::Result;

/// Nothing at all, or `--shot [path]`. A caller is often an agent: anything
/// else it mistypes must fail, not open a second office on the user's screen.
fn opens_window(args: &[&str]) -> bool {
    matches!(args, [] | ["--shot"] | ["--shot", _])
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `floating` was the window's subcommand while a terminal front end
    // existed; still accepted so old invocations keep working.
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .skip_while(|a| *a == "floating")
        .collect();
    match args.first() {
        Some(&"hook") => {
            let source = match args.get(1..) {
                Some(["--source", s, ..]) => Some(*s),
                _ => None,
            };
            hook::forward(source);
            return Ok(());
        }
        Some(&cmd @ ("connect" | "disconnect")) => {
            return match (cmd, args.get(1)) {
                ("connect", None) => hook::connect(),
                ("disconnect", None) => hook::disconnect(),
                ("connect", Some(&"dsh")) => dsh::connect(),
                ("disconnect", Some(&"dsh")) => dsh::disconnect(),
                ("connect", Some(&"codex")) => codex::connect(),
                ("disconnect", Some(&"codex")) => codex::disconnect(),
                ("connect", Some(&"cursor")) => cursor::connect(),
                ("disconnect", Some(&"cursor")) => cursor::disconnect(),
                // A typo must not touch Claude Code's hooks instead.
                (_, Some(other)) => {
                    anyhow::bail!(crate::tr!(
                        "不认识 {other}：只有 {cmd}、{cmd} dsh、{cmd} codex、{cmd} cursor",
                        "unknown {other}: only {cmd}, {cmd} dsh, {cmd} codex, {cmd} cursor"
                    ))
                }
                _ => unreachable!(),
            };
        }
        Some(&"doctor") => return doctor::run(),
        Some(&"stats") => return report::cli(&args[1..]),
        Some(&"roles") => return roles::cli(&args[1..]),
        Some(&"dispatch") => return roles::dispatch_cli(&args[1..]),
        Some(
            &cmd @ ("say" | "stop" | "redirect" | "finish" | "unarchive" | "cancel" | "tasks"
            | "op"),
        ) => match control::cli(cmd, &args[1..])? {
            0 => return Ok(()),
            code => std::process::exit(code),
        },
        // Lets `brew test` and bug reports check the install without opening the window.
        Some(&"--version") => {
            println!("agent-office {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ if opens_window(&args) => {}
        _ => {
            eprintln!(
                "{}",
                tr!(
                    "不认识的命令：{}。不带参数打开办公室；用法见 README",
                    "unknown command: {}. Run it without arguments to open the office; see the README for usage",
                    args.join(" ")
                )
            );
            std::process::exit(2);
        }
    }
    let socket = hook::socket_path();
    hook::prepare_socket_dir(&socket)?;
    if let Some(warning) = doctor::socket_in_use(&socket) {
        eprintln!("{warning}");
        return Ok(());
    }
    if keeps_records(&args) {
        store::start_window();
    }
    // The windows look out on Victoria Harbour, so the sky keeps Hong Kong's
    // time whatever zone the machine is in.
    pixtuoid_scene::sky::set_clock_zone(fun::utc_offset());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let shot = (args.first() == Some(&"--shot"))
        .then(|| args.get(1).map_or("floating.png".into(), Into::into));
    floating::run(&rt, shot)
}

/// Whether this window looks after the records on disk. A shot only looks at
/// the office, beside whichever window is really in use.
fn keeps_records(args: &[&str]) -> bool {
    args.is_empty()
}

#[cfg(test)]
mod tests {
    use super::{keeps_records, opens_window};

    /// A shot taken to check the look once moved and cleaned the real tasks.
    #[test]
    fn a_shot_leaves_the_records_alone() {
        assert!(keeps_records(&[]));
        for shot in [&["--shot"][..], &["--shot", "out.png"]] {
            assert!(opens_window(shot) && !keeps_records(shot), "{shot:?}");
        }
    }

    /// A mistyped command used to open the office. The window's own two
    /// forms still have to; `floating` is gone before this is asked.
    #[test]
    fn only_no_arguments_or_a_shot_open_the_window() {
        for window in [&[][..], &["--shot"], &["--shot", "out.png"]] {
            assert!(opens_window(window), "{window:?}");
        }
        for other in [
            &["task"][..],
            &["--help"],
            &["stpo", "--task", "17"],
            &["out.png", "--shot"],
            &["--shot", "out.png", "stop"],
        ] {
            assert!(!opens_window(other), "{other:?} would open the office");
        }
    }
}
