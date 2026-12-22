//! disc-ripper: capture a disc into an image, identify it with an agent, rip it with MakeMKV, file it.
//!
//!   disc-ripper watch [DEVICE ...]              capture each inserted disc, eject, queue it (default: [drives])
//!   disc-ripper capture DEVICE [--retry-minutes N]  image the disc, eject (capture.eject); exit 1 if not verified
//!   disc-ripper finish FOLDER [--device DEV]    Blu-ray: decrypt the image; DVD: check its NAV packs (re-read bad spots from DEV)
//!   disc-ripper process CAPTURE [--no-apply] [--reidentify]   identify (again with --reidentify), rip, plan, review, file
//!   disc-ripper identify CAPTURE [--label L] [--force]
//!   disc-ripper rip CAPTURE [OUT]
//!   disc-ripper file RUN_DIR [--apply]
//!   disc-ripper ops                             one tool op: {"op": ..., "args": {...}} on stdin
//!   disc-ripper mcp-server                      the agent's tools over MCP stdio (RIP_RUN_DIR, RIP_ROLE, RIP_CAPTURE)
//!   disc-ripper discdb update|build|lookup HASH
//!   disc-ripper udf list IMAGE | extract IMAGE OUT [--only PATH ...]
//!   disc-ripper dvd-cells ISO TITLE DIR        a DVD title by its cells, decrypted, into DIR/VIDEO_TS (the rip's last resort)
//!   disc-ripper nav-check IMAGE                 a DVD image's NAV packs that hold other sectors' data (read only)
//!   disc-ripper menus show CAPTURE OUTDIR       a DVD's menu pages (pictures, text, button targets) into OUTDIR
//!   disc-ripper notify test                     send a test notification to every target
//!   disc-ripper library setup [--describe TEXT] an agent proposes the library's layout; written once confirmed
//!   disc-ripper library setup --accept FILE     write a proposal into the settings
//!   disc-ripper library show                    the layout in use, checked against the library
//!   disc-ripper retention [--apply]             the images [retention] would delete or archive now; --apply does it
//!   disc-ripper queue [--all] [--json]          what `watch` has waiting and what each disc is doing
//!   disc-ripper queue add CAPTURE [--reidentify]  queue a capture (again) for `watch` to process
//!   disc-ripper hooks run CAPTURE [EVENT]       run the command hooks again for a capture's last EVENT (filed)
//!   disc-ripper config check                    check the settings: hook programs, event names, targets

mod acp;
mod capture;
mod config;
mod ddrescue;
mod discdb;
mod drive;
mod dvdcells;
mod file;
mod hooks;
mod identify;
mod layout;
mod library;
mod makemkv;
mod mcp;
mod menus;
mod media;
mod navcheck;
mod notify;
mod ops;
mod pipeline;
mod queue;
mod retention;
mod rip;
mod salvage;
mod tmdb;
mod tools;
mod udf;
mod util;

fn usage(code: i32) -> ! {
    let doc = include_str!("main.rs").lines().take_while(|l| l.starts_with("//!")).map(|l| l.trim_start_matches("//!").trim_start_matches(' ')).collect::<Vec<_>>().join("\n");
    if code == 0 {
        println!("{doc}");
    } else {
        eprintln!("{doc}");
    }
    std::process::exit(code)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else { usage(2) };
    let rest = &args[1..];
    let res = match cmd.as_str() {
        "watch" => pipeline::cli_watch(rest),
        "capture" => capture::cli_capture(rest),
        "finish" => capture::cli_finish(rest),
        "process" => pipeline::cli_process(rest),
        "identify" => identify::cli(rest),
        "rip" => rip::cli(rest),
        "file" => file::cli(rest),
        "ops" => ops::cli(rest),
        "mcp-server" => mcp::serve(),
        "discdb" => discdb::cli(rest),
        "udf" => udf::cli(rest),
        "dvd-cells" => dvdcells::cli(rest),
        "nav-check" => navcheck::cli(rest),
        "menus" => menus::cli(rest),
        "notify" => notify::cli(rest),
        "library" => layout::cli(rest),
        "retention" => retention::cli(rest),
        "queue" => queue::cli(rest),
        "hooks" => hooks::cli(rest),
        "config" => config::cli(rest),
        "-h" | "--help" | "help" => usage(0),
        _ => usage(2),
    };
    // Command hooks run on a thread of their own: let them finish before exiting.
    hooks::wait();
    if let Err(e) = res {
        eprintln!("disc-ripper {cmd}: {e:#}");
        std::process::exit(1);
    }
}
