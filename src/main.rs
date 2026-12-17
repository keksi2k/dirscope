#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod fmt;
mod i18n;
mod platform;
mod scan;
mod tree;
mod treemap;

use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
dirscope - fast folder size analyzer

USAGE:
  dirscope [PATH] [--scan]          open the GUI (optionally scan PATH right away)
  dirscope --cli PATH [OPTIONS]     scan PATH and print a summary

CLI OPTIONS:
  --no-mft      do not use the NTFS MFT reader
  --all-fs      cross file system boundaries (Unix)
  --top N       number of largest entries to list (default 20)";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        platform::attach_console();
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if args.first().is_some_and(|a| a == "--cli") {
        platform::attach_console();
        return cli(&args[1..]);
    }
    let path = args.iter().find(|a| !a.starts_with("--")).map(PathBuf::from);
    let auto_scan = args.iter().any(|a| a == "--scan");
    match app::run(path, auto_scan) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn cli(args: &[String]) -> ExitCode {
    let mut opts = scan::Options::default();
    let mut top = 20usize;
    let mut path = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--no-mft" => opts.allow_mft = false,
            "--all-fs" => opts.one_file_system = false,
            "--top" => top = it.next().and_then(|n| n.parse().ok()).unwrap_or(top),
            p => path = Some(PathBuf::from(p)),
        }
    }
    let Some(path) = path else {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    };

    let progress = scan::Progress::default();
    let tree = std::sync::Mutex::new(tree::Tree::new(PathBuf::new()));
    let out = match scan::scan(&path, &opts, &progress, &tree) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let t = tree.into_inner().unwrap();
    let root = &t.nodes[0];
    if let Some(why) = &out.mft_fallback {
        println!("MFT reader not used: {why}");
    }
    println!(
        "{}  [{:?}, {}]\n  size {}   files {}   folders {}   unreadable {}",
        t.root_path().display(),
        out.method,
        fmt::duration(out.elapsed),
        fmt::size(root.size),
        fmt::count(root.files, ','),
        fmt::count(root.dirs, ','),
        out.errors,
    );
    println!();
    for &c in root.children.iter().take(top) {
        let n = &t.nodes[c as usize];
        println!(
            "{:>10}  {:>12} files  {}{}",
            fmt::size(n.size),
            fmt::count(n.files, ','),
            n.name,
            if n.is_dir { "\\" } else { "" }
        );
    }
    ExitCode::SUCCESS
}
