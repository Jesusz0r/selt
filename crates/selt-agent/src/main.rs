//! CLI entry point for `selt-agent` prefix diagnostics and doctor checks.
#![forbid(unsafe_code)]

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use selt_agent::front_matter::{FrontMatterOpts, build_frozen_system};

fn default_user_paths() -> (Option<PathBuf>, Option<PathBuf>) {
    let Some(home) = env::var_os("HOME").filter(|h| !h.is_empty()) else {
        return (None, None);
    };
    let agents = PathBuf::from(&home).join(".agents");
    (Some(agents.join("AGENTS.md")), Some(agents.join("skills")))
}

fn print_help() {
    println!("selt-agent {}", env!("CARGO_PKG_VERSION"));
    println!("Usage:");
    println!("  selt-agent --prefix-measure [dir]   Measure deterministic Zone 1 byte breakdown");
    println!("  selt-agent --doctor [dir]           Print frozen front-matter & skill diagnostics");
    println!("  selt-agent --version                Print binary version");
}

fn run_prefix_measure(dir: PathBuf) {
    let (user_agents_path, user_skill_dir) = default_user_paths();
    let frozen = build_frozen_system(&FrontMatterOpts {
        cwd: dir,
        user_agents_path,
        user_skill_dir,
        date_override: None,
        include_probes: false,
    });
    println!("System UTF-8 bytes: {}", frozen.system.len());
    for section in [
        "identity",
        "environment",
        "user_instructions",
        "skill_index",
        "project_instructions",
    ] {
        let bytes = frozen.section_bytes.get(section).copied().unwrap_or(0);
        println!("  {section}: {bytes}");
    }
    println!(
        "  skills discovered: {}, omitted: {}, scan_capped: {}",
        frozen.diagnostics.skills_discovered,
        frozen.diagnostics.skills_omitted,
        frozen.diagnostics.scan_capped
    );
}

fn run_doctor(dir: PathBuf) {
    let (user_agents_path, user_skill_dir) = default_user_paths();
    let frozen = build_frozen_system(&FrontMatterOpts {
        cwd: dir,
        user_agents_path,
        user_skill_dir,
        date_override: None,
        include_probes: false,
    });
    println!("selt-agent doctor:");
    println!(
        "  user_instructions: {}",
        frozen.diagnostics.user_instructions.as_str()
    );
    println!(
        "  project_instructions: {}",
        frozen.diagnostics.project_instructions.as_str()
    );
    println!(
        "  skills_discovered: {}",
        frozen.diagnostics.skills_discovered
    );
    println!("  skills_omitted: {}", frozen.diagnostics.skills_omitted);
    println!("  scan_capped: {}", frozen.diagnostics.scan_capped);
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--prefix-measure") => {
            let dir = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            run_prefix_measure(dir);
            ExitCode::SUCCESS
        }
        Some("--doctor") => {
            let dir = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            run_doctor(dir);
            ExitCode::SUCCESS
        }
        Some("--version" | "-V") => {
            println!("selt-agent {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") | None => {
            print_help();
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown argument: {other}");
            print_help();
            ExitCode::from(2)
        }
    }
}
