//! `reims-restore`: the library's restore as a program of its own, for a launcher that
//! runs it as a child process. `--json` writes one event to a line on stdout.

use anyhow::{Context, Result, bail};
use reims_restore::pipeline::{Event, Finish, Restore, finish_eacs, run};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

fn flag_val(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        bail!(
            "usage: reims-restore <restore --ipsw <path> --dir <dir> [--disk-gib <N>] [--ecid <hex>] [--json] | finish-eacs --dir <dir> [--json]>"
        );
    }
    let json_mode = has_flag(&args, "--json");
    match args[1].as_str() {
        "restore" => {
            let ipsw = PathBuf::from(flag_val(&args, "--ipsw").context("missing --ipsw")?);
            let dir = PathBuf::from(flag_val(&args, "--dir").context("missing --dir")?);
            let disk_gib: u64 = flag_val(&args, "--disk-gib")
                .map(|s| s.parse().context("parse disk_gib"))
                .transpose()?
                .unwrap_or(64);
            let ecid: Option<u64> = flag_val(&args, "--ecid")
                .map(|s| {
                    let trimmed = s
                        .strip_prefix("0x")
                        .or_else(|| s.strip_prefix("0X"))
                        .unwrap_or(&s);
                    u64::from_str_radix(trimmed, 16).context("parse ecid_hex")
                })
                .transpose()?;
            std::fs::create_dir_all(&dir).with_context(|| format!("mkdir {}", dir.display()))?;
            let req = Restore {
                ipsw,
                dir,
                disk_size: disk_gib << 30,
                ecid,
            };
            let cancel = AtomicBool::new(false);
            let mut last_pct: u64 = 101;
            let mut last_what = String::new();
            let mut on_event = |ev: Event| match ev {
                Event::Step(s) => {
                    if json_mode {
                        println!("{}", json!({"event": "step", "message": s}));
                    } else {
                        eprintln!("[step] {s}");
                    }
                }
                Event::Note(s) => {
                    if json_mode {
                        println!("{}", json!({"event": "note", "message": s}));
                    } else {
                        eprintln!("[note] {s}");
                    }
                }
                Event::Progress { what, done, total } => {
                    let pct = (done * 100).checked_div(total).unwrap_or(100);
                    if what != last_what
                        || pct >= last_pct.saturating_add(5)
                        || pct == 100
                        || last_pct > 100
                    {
                        if json_mode {
                            println!(
                                "{}",
                                json!({"event": "progress", "what": what, "done": done, "total": total})
                            );
                        } else {
                            eprintln!("[progress] {what}: {pct}% ({done}/{total})");
                        }
                        last_pct = pct;
                        last_what = what;
                    }
                }
            };
            let res = run(&req, &mut on_event, &cancel)?;
            if json_mode {
                println!(
                    "{}",
                    json!({
                        "event": "done",
                        "ecid": format!("0x{:016x}", res.ecid),
                        "version": res.version,
                        "build": res.build,
                    })
                );
            } else {
                println!("ECID=0x{:016x}", res.ecid);
                println!("VERSION={}", res.version);
                println!("BUILD={}", res.build);
            }
            Ok(())
        }
        "finish-eacs" => {
            let dir = PathBuf::from(flag_val(&args, "--dir").context("missing --dir")?);
            let res = finish_eacs(&dir)?;
            if json_mode {
                let out = match res {
                    Finish::Ready => json!({"status": "ready"}),
                    Finish::FirstBootLeft => json!({"status": "first_boot_left"}),
                    Finish::BootAgain(msg) => json!({"status": "boot_again", "message": msg}),
                };
                println!("{out}");
            } else {
                match res {
                    Finish::Ready => println!("FINISH=Ready"),
                    Finish::FirstBootLeft => println!("FINISH=FirstBootLeft"),
                    Finish::BootAgain(msg) => println!("FINISH=BootAgain: {msg}"),
                }
            }
            Ok(())
        }
        other => bail!("unknown subcommand: {other}"),
    }
}
