mod domains;
mod infra;
mod services;

use anyhow::{Result, anyhow};
use infra::config::Config;
use infra::telegram::TelegramClient;
use infra::telegram_bot::TelegramBot;
use infra::util;
use services::reader::ReaderService;
use services::send::SendService;
use std::env;
use tokio::sync::watch;

/// Upper bound on how long `run` waits for both tasks to wind down after a
/// shutdown signal before the process exits anyway.
const SHUTDOWN_GRACE_SECS: u64 = 10;

/// Usage line for the `report` command.
const REPORT_USAGE: &str = "Usage: news-scout report <chat_id> <prompt_file> [--send]";

fn spawn_signal_watcher(tx: &watch::Sender<bool>) {
    let tx = tx.clone();

    tokio::spawn(async move {
        util::shutdown_signal().await;
        let _ = tx.send(true);
    });
}

/// Parses the arguments of the `report` command. `--send` may appear anywhere
/// after the command name; the remaining arguments are the chat id and the
/// prompt file, in that order.
fn parse_report_args(args: &[String]) -> Result<(i64, &str, bool)> {
    let mut send = false;
    let mut positional = Vec::new();

    for arg in args {
        match arg.as_str() {
            "--send" => send = true,
            flag if flag.starts_with("--") => {
                return Err(anyhow!("Unknown flag: {flag}\n{REPORT_USAGE}"));
            }
            value => positional.push(value),
        }
    }

    let chat_id = positional
        .first()
        .copied()
        .ok_or_else(|| anyhow!("{REPORT_USAGE}"))?
        .parse::<i64>()
        .map_err(|e| anyhow!("Invalid chat id: {e}\n{REPORT_USAGE}"))?;

    let prompt_path = positional
        .get(1)
        .copied()
        .ok_or_else(|| anyhow!("{REPORT_USAGE}"))?;

    if let Some(extra) = positional.get(2) {
        return Err(anyhow!("Unexpected argument: {extra}\n{REPORT_USAGE}"));
    }

    Ok((chat_id, prompt_path, send))
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();

    let args: Vec<String> = env::args().collect();
    let command = match args.get(1) {
        Some(cmd) => cmd.as_str(),
        None => {
            eprintln!("Usage: news-scout <run|read|auth|send|send-test-report|report>");
            std::process::exit(1);
        }
    };

    let config = Config::load()?;

    let _sentry_guard = if let Some(dsn) = &config.sentry_dsn {
        log::info!("Initializing Sentry...");
        Some(sentry::init((
            dsn.as_str(),
            sentry::ClientOptions {
                release: sentry::release_name!(),
                ..Default::default()
            },
        )))
    } else {
        None
    };

    match command {
        "run" => {
            let (tx, rx) = watch::channel(false);
            spawn_signal_watcher(&tx);

            let cfg = config.clone();
            let reader = tokio::spawn(services::supervisor::supervise(
                "read",
                tx.clone(),
                move |rx| {
                    let cfg = cfg.clone();

                    async move {
                        let mut service = ReaderService::new(cfg).await?;
                        service.run(&mut { rx }).await
                    }
                },
            ));

            let cfg = config.clone();
            let send = tokio::spawn(services::supervisor::supervise(
                "send",
                tx.clone(),
                move |rx| {
                    let cfg = cfg.clone();

                    async move {
                        let service = SendService::new(cfg).await?;
                        service.run(&mut { rx }).await
                    }
                },
            ));

            let joined = async {
                let reader = reader.await;
                let send = send.await;

                match (reader, send) {
                    (Err(e), _) | (_, Err(e)) => {
                        Err(anyhow::anyhow!("supervised task failed: {e}"))
                    }
                    (Ok(Err(e)), _) | (_, Ok(Err(e))) => Err(e),
                    (Ok(Ok(())), Ok(Ok(()))) => Ok(()),
                }
            };

            tokio::pin!(joined);

            let mut watch_rx = rx.clone();
            let outcome = tokio::select! {
                result = &mut joined => Some(result),
                _ = util::wait_shutdown(&mut watch_rx) => None,
            };

            match outcome {
                Some(result) => result?,
                None => {
                    log::info!(
                        "Shutdown signal received; waiting up to {SHUTDOWN_GRACE_SECS}s for tasks to stop."
                    );

                    match tokio::time::timeout(
                        std::time::Duration::from_secs(SHUTDOWN_GRACE_SECS),
                        &mut joined,
                    )
                    .await
                    {
                        Ok(result) => result?,
                        Err(_) => {
                            log::warn!(
                                "Tasks did not stop within {SHUTDOWN_GRACE_SECS}s; exiting anyway."
                            );
                        }
                    }
                }
            }
        }
        "read" => {
            let (tx, rx) = watch::channel(false);
            spawn_signal_watcher(&tx);

            let mut shutdown = rx;
            let mut reader = ReaderService::new(config).await?;
            reader.run(&mut shutdown).await?;
        }
        "auth" => {
            let client = TelegramClient::new(
                config.api_id,
                config.api_hash.clone(),
                config.session_file.clone(),
            )
            .await?;

            client.authorize().await?;
        }
        "send" => {
            let (tx, rx) = watch::channel(false);
            spawn_signal_watcher(&tx);

            let mut shutdown = rx;
            let send = SendService::new(config).await?;
            send.run(&mut shutdown).await?;
        }
        "send-test-report" => {
            let bot = TelegramBot::new(
                config.report_token.clone(),
                config.report_chat_id.chat_id,
                config.report_chat_id.thread_id,
            );

            bot.send_message("This is where forwarded messages will go.")
                .await?;
        }
        "report" => {
            let report_args = args.get(2..).unwrap_or_default();
            let (chat_id, prompt_path, send) = parse_report_args(report_args)?;

            let service = services::report::ReportService::new(config).await?;
            service.run(chat_id, prompt_path, send).await?;
        }
        _ => {
            eprintln!("Unknown command: {command}");
            eprintln!("Usage: news-scout [run|read|auth|send|send-test-report|report]");
            std::process::exit(1);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn test_parse_report_args_without_send() {
        let values = args(&["-1001", "prompt.md"]);
        let (chat_id, prompt_path, send) = parse_report_args(&values).unwrap();

        assert_eq!(chat_id, -1001);
        assert_eq!(prompt_path, "prompt.md");
        assert!(!send);
    }

    #[test]
    fn test_parse_report_args_accepts_send_anywhere() {
        let leading = args(&["--send", "-1001", "prompt.md"]);
        assert!(parse_report_args(&leading).unwrap().2);

        let trailing = args(&["-1001", "prompt.md", "--send"]);
        assert!(parse_report_args(&trailing).unwrap().2);
    }

    #[test]
    fn test_parse_report_args_rejects_missing_positional() {
        assert!(parse_report_args(&args(&["-1001"])).is_err());
        assert!(parse_report_args(&args(&[])).is_err());
    }

    #[test]
    fn test_parse_report_args_rejects_unknown_flag() {
        assert!(parse_report_args(&args(&["-1001", "prompt.md", "--nope"])).is_err());
    }

    #[test]
    fn test_parse_report_args_rejects_extra_positional() {
        assert!(parse_report_args(&args(&["-1001", "prompt.md", "extra"])).is_err());
    }
}
