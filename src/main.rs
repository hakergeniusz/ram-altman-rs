//! ram-altman - Rust rewrite of the daily RAM correspondence.
//!
//! Usage:
//!   ram-altman                Log a sample and send the daily email if due
//!   ram-altman --status       Print current memory figures and exit
//!   ram-altman --dry-run      Print the email that would be sent and exit
//!   ram-altman --ram-spent    Report RAM spent on the Rust rewrite (issue #6)
//!   ram-altman --ram-spent --send   Send that report to the configured recipient
//!
//! Cron (every 5 minutes):
//!   */5 * * * * /path/to/ram-altman

use ram_altman::{
    acquire_lock, compose, last_sent_file, log_sample, measure_ram_spent, render_message,
    send_email, Config, Memory,
};
use std::fs;

const USAGE: &str = "\
Usage: ram-altman [OPTION]

  (no option)       Log a sample and send the daily email if due
  --status          Print current memory figures
  --dry-run         Preview the email without sending or changing state
  --ram-spent       Report RAM spent on the Rust rewrite (issue #6)
      --send        With --ram-spent, actually send that report
  -h, --help        Show this help

Environment:
  RAM_ALTMAN_TO, RAM_ALTMAN_FROM, RAM_ALTMAN_FROM_NAME,
  RAM_ALTMAN_THRESHOLD, RAM_ALTMAN_STATE_DIR, RAM_ALTMAN_MEMINFO,
  RAM_ALTMAN_MODEL (assistant used for the rewrite)";

fn main() {
    // Rust ignores SIGPIPE by default; shell tools do not. Restore the
    // default so `ram-altman --ram-spent | head` exits quietly.
    #[cfg(unix)]
    {
        extern "C" {
            fn signal(signal: i32, handler: usize) -> usize;
        }
        const SIGPIPE: i32 = 13;
        const SIG_DFL: usize = 0;
        unsafe {
            signal(SIGPIPE, SIG_DFL);
        }
    }

    if let Err(error) = run() {
        eprintln!("ram-altman: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("-h") | Some("--help") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some("--status") => {
            let config = Config::from_env()?;
            Memory::read(&config.meminfo)?.print_status();
            return Ok(());
        }
        Some("--dry-run") => {
            return dry_run();
        }
        Some("--ram-spent") => {
            return ram_spent(&args[1..]);
        }
        Some(option) => return Err(format!("unknown option: {option} (try --help)")),
        None => {}
    }

    daily_run()
}

fn dry_run() -> Result<(), String> {
    let mut config = Config::from_env()?;
    let memory = Memory::read(&config.meminfo)?;
    memory.print_status();

    if !memory.is_over_threshold(config.threshold_pct) {
        println!(
            "No email: available RAM is not above {}%.",
            config.threshold_pct
        );
        return Ok(());
    }

    let email = compose(&config.state_dir, &memory, &config, true)?;
    if config.recipient.is_empty() {
        config.recipient = "recipient-not-set@example.com".to_owned();
    }
    if config.sender.is_empty() {
        config.sender = "sender-not-set@example.com".to_owned();
    }
    println!();
    print!("{}", render_message(&email, &config)?);
    Ok(())
}

fn ram_spent(rest: &[String]) -> Result<(), String> {
    for argument in rest {
        match argument.as_str() {
            "--send" => {}
            other => {
                return Err(format!(
                    "unknown option for --ram-spent: {other} (try --help)"
                ))
            }
        }
    }
    let send = rest.iter().any(|arg| arg == "--send");
    let spent = measure_ram_spent();
    let email = spent.email();

    if send {
        let config = Config::from_env()?;
        if config.recipient.is_empty() {
            return Err("RECIPIENT is not set".to_owned());
        }
        if config.sender.is_empty() {
            return Err("SENDER is not set".to_owned());
        }
        send_email(&email, &config).map_err(|_| {
            "email failed to send; the global pool still awaits your report".to_owned()
        })?;
        println!("Rewrite report sent. RAM returned to the global pool.");
    } else {
        println!("{}", spent.report());
        println!();
        print!("{}", render_message(&email, &Config::from_env()?)?);
    }
    Ok(())
}

fn daily_run() -> Result<(), String> {
    let config = Config::from_env()?;
    if config.recipient.is_empty() {
        return Err("RECIPIENT is not set".to_owned());
    }
    if config.sender.is_empty() {
        return Err("SENDER is not set".to_owned());
    }

    fs::create_dir_all(&config.state_dir)
        .map_err(|err| format!("cannot create {}: {err}", config.state_dir.display()))?;

    // Stop overlapping runs from both sending today's email.
    let _lock = acquire_lock(&config.state_dir)?;
    if _lock.is_none() {
        return Ok(());
    }

    let memory = Memory::read(&config.meminfo)?;
    log_sample(&config.state_dir, &memory)?;

    if !memory.is_over_threshold(config.threshold_pct) {
        return Ok(());
    }

    let today = today()?;
    let last = last_sent_file(&config.state_dir);
    let previous = fs::read_to_string(&last).unwrap_or_default();
    if previous.trim() == today {
        return Ok(());
    }

    let email = compose(&config.state_dir, &memory, &config, false)?;
    send_email(&email, &config)
        .map_err(|_| "email failed to send; will try again on the next run".to_owned())?;

    // Recorded only after a successful send, so a failure gets retried.
    fs::write(&last, format!("{today}\n"))
        .map_err(|err| format!("cannot write {}: {err}", last.display()))?;
    Ok(())
}

fn today() -> Result<String, String> {
    let output = std::process::Command::new("date")
        .arg("+%F")
        .output()
        .map_err(|err| format!("failed to run date: {err}"))?;
    if !output.status.success() {
        return Err("date failed".to_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}
