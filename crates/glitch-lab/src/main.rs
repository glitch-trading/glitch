use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use glitch_lab::compare::leaderboard::command as leaderboard;
use glitch_lab::viewer::{SERVE_USAGE, maker_competition_html, serve_command};
use glitch_lab::{
    evidence::TrialLedger, maker_report, series_quality::Report, study::StudyDeclaration,
};

mod declare_command;
mod gate_command;
mod golden;
mod idea_command;
mod polymarket_costs;
mod solana_fills;

const SNAPSHOT_USAGE: &str = "glitch-lab export-snapshot <registry.sqlite3> <new-snapshot-file>";

fn export_snapshot(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    glitch_store::Registry::export_snapshot(source, destination)?;
    Ok(())
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1).peekable();
    if args
        .peek()
        .is_some_and(|command| command == "replay-binary-book")
    {
        let options: Result<Vec<_>, _> = args.skip(1).map(|arg| arg.into_string()).collect();
        let result = options
            .map_err(|_| "replay arguments must be UTF-8".into())
            .and_then(|options| {
                glitch_lab::registry_command::dispatch("replay-binary-book", &options)
                    .ok_or("missing replay command")?
            });
        return match result {
            Ok(output) => {
                print!("{output}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args
        .peek()
        .is_some_and(|command| command == "export-snapshot")
    {
        let paths: Vec<_> = args.skip(1).map(PathBuf::from).collect();
        if matches!(paths.as_slice(), [flag] if flag == std::path::Path::new("--help") || flag == std::path::Path::new("-h"))
        {
            println!("Usage: {SNAPSHOT_USAGE}");
            return ExitCode::SUCCESS;
        }
        let [source, destination] = paths.as_slice() else {
            eprintln!("Usage: {SNAPSHOT_USAGE}");
            return ExitCode::FAILURE;
        };
        return match export_snapshot(source, destination) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args.peek().is_some_and(|command| command == "report") {
        let options: Result<Vec<_>, _> = args.skip(1).map(|arg| arg.into_string()).collect();
        return match options {
            Ok(options) if matches!(options.as_slice(), [flag] if flag == "--help" || flag == "-h") =>
            {
                println!("Usage: {}", glitch_lab::tearsheet::run::USAGE);
                ExitCode::SUCCESS
            }
            Ok(options) => match glitch_lab::tearsheet::run::command(&options) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("glitch-lab: {error}");
                    ExitCode::FAILURE
                }
            },
            Err(_) => {
                eprintln!("glitch-lab: report arguments must be UTF-8");
                ExitCode::FAILURE
            }
        };
    }
    if args.peek().is_some_and(|command| command == "leaderboard") {
        let options: Vec<_> = args.skip(1).collect();
        return match leaderboard::run(&options) {
            Ok(output) => {
                println!("{}", output.trim_end());
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args.peek().is_some_and(|command| command == "declare") {
        let options: Vec<_> = args.skip(1).map(PathBuf::from).collect();
        return match declare_command::run(&options) {
            Ok(output) => {
                println!("{output}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args.peek().is_some_and(|command| command == "golden") {
        let options: Vec<_> = args.skip(1).map(PathBuf::from).collect();
        let root = match options.as_slice() {
            [check] if check == std::path::Path::new("check") => std::path::Path::new("golden"),
            [check, root] if check == std::path::Path::new("check") => root,
            _ => {
                eprintln!("Usage: glitch-lab golden check [golden-directory]");
                return ExitCode::FAILURE;
            }
        };
        return match golden::check(root) {
            Ok(digests) => {
                for digest in digests {
                    println!("{digest}");
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args.peek().is_some_and(|command| command == "gate") {
        let options: Vec<_> = args.skip(1).map(PathBuf::from).collect();
        return match gate_command::run(&options) {
            Ok(output) => {
                println!("{output}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args
        .peek()
        .is_some_and(|command| command == "validate-series")
    {
        let paths: Vec<_> = args.skip(1).map(PathBuf::from).collect();
        return match validate_series(&paths) {
            Ok(false) => ExitCode::SUCCESS,
            Ok(true) => ExitCode::from(2),
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args.peek().is_some_and(|command| command == "ideas") {
        let options: Vec<_> = args.skip(1).map(PathBuf::from).collect();
        return match idea_command::run(&options) {
            Ok(output) => {
                println!("{output}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args
        .peek()
        .is_some_and(|command| command == "maker-competition")
    {
        let paths: Vec<_> = args.skip(1).map(PathBuf::from).collect();
        return match maker_competition(&paths) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args.peek().is_some_and(|command| command == "serve") {
        let options: Result<Vec<_>, _> = args.skip(1).map(|arg| arg.into_string()).collect();
        return match options {
            Ok(options) => match serve_command(&options, || true) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("glitch-lab: {error}");
                    ExitCode::FAILURE
                }
            },
            Err(_) => {
                eprintln!("glitch-lab: serve arguments must be UTF-8");
                ExitCode::FAILURE
            }
        };
    }
    if args
        .peek()
        .is_some_and(|command| command == "sharpe-report")
    {
        let paths: Vec<_> = args.skip(1).map(PathBuf::from).collect();
        return match sharpe_report(&paths) {
            Ok(report) => {
                println!("{report}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args
        .peek()
        .is_some_and(|command| command == "multitest-report")
    {
        let paths: Vec<_> = args.skip(1).map(PathBuf::from).collect();
        return match multitest_report(&paths) {
            Ok(report) => {
                println!("{report}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args
        .peek()
        .is_some_and(|command| command == "polymarket-costs")
    {
        let paths: Vec<_> = args.skip(1).map(PathBuf::from).collect();
        return match polymarket_costs::run(&paths) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args.peek().is_some_and(|command| command == "solana-fills") {
        let paths: Vec<_> = args.skip(1).map(PathBuf::from).collect();
        return match solana_fills::run(&paths) {
            Ok(digest) => {
                println!("{digest}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("glitch-lab: {error}");
                ExitCode::FAILURE
            }
        };
    }

    eprintln!("Usage: glitch-lab golden check [golden-directory]");
    eprintln!("       glitch-lab sharpe-report <declaration.toml> <registry.sqlite3>");
    eprintln!("       {}", declare_command::USAGE);
    eprintln!("       {MULTITEST_USAGE}");
    eprintln!("       {}", leaderboard::USAGE);
    eprintln!("       {}", solana_fills::USAGE);
    eprintln!("       {}", polymarket_costs::USAGE);
    eprintln!("       glitch-lab validate-series <archive.json>");
    eprintln!("       {SERVE_USAGE}");
    eprintln!("       {SNAPSHOT_USAGE}");
    eprintln!("       {}", glitch_lab::tearsheet::run::USAGE);
    eprintln!("       {MAKER_USAGE}");
    eprintln!("       {}", gate_command::USAGE);
    eprintln!("       {}", idea_command::USAGE);
    ExitCode::FAILURE
}

fn sharpe_report(paths: &[PathBuf]) -> Result<String, Box<dyn std::error::Error>> {
    let [declaration, registry] = paths else {
        return Err("Usage: glitch-lab sharpe-report <declaration.toml> <registry.sqlite3>".into());
    };
    let study = StudyDeclaration::from_toml(&std::fs::read_to_string(declaration)?)?;
    Ok(TrialLedger::read_only(registry, &study)?.sharpe_report()?)
}

const MULTITEST_USAGE: &str = "glitch-lab multitest-report <plan.json> <panel.json>";

fn multitest_report(paths: &[PathBuf]) -> Result<String, Box<dyn std::error::Error>> {
    let [plan, panel] = paths else {
        return Err(format!("Usage: {MULTITEST_USAGE}").into());
    };
    let plan = glitch_canon::Strict::decode(&std::fs::read(plan)?)?;
    let panel = glitch_canon::Strict::decode(&std::fs::read(panel)?)?;
    let report = glitch_stats::multitest::evaluate(&plan, &panel)?;
    Ok(serde_json::to_string(&report)?)
}

fn validate_series(paths: &[PathBuf]) -> Result<bool, Box<dyn std::error::Error>> {
    let [path] = paths else {
        return Err("Usage: glitch-lab validate-series <archive.json>".into());
    };
    let report = Report::read(path)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(report.is_quarantined())
}

const MAKER_USAGE: &str = "glitch-lab maker-competition INPUT [--html]";

fn maker_competition(paths: &[PathBuf]) -> Result<(), Box<dyn std::error::Error>> {
    match paths {
        [path] => {
            let input = maker_report::Input::read(path)?;
            serde_json::to_writer_pretty(io::stdout().lock(), &input.report()?)?;
            println!();
        }
        [path, flag] if flag.as_os_str() == "--html" => {
            println!("{}", maker_competition_html(path)?);
        }
        _ => return Err(format!("Usage: {MAKER_USAGE}").into()),
    }
    Ok(())
}
