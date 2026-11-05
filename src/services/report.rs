use crate::domains::message::Message;
use crate::domains::message::MessageRepository;
use crate::domains::peer::PeerRepository;
use crate::infra::config::Config;
use crate::infra::db::Db;
use crate::infra::llm::LlmClient;
use crate::infra::telegram_bot::TelegramBot;
use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveDate, TimeZone};
use std::collections::{HashMap, HashSet};
use std::fs;

pub struct ReportService {
    message_repo: MessageRepository,
    peer_repo: PeerRepository,
    llm: LlmClient,
    bot: TelegramBot,
    max_chars: usize,
}

impl ReportService {
    pub async fn new(config: Config) -> Result<Self> {
        let db = Db::new(&config.database_path).await?;
        let message_repo = MessageRepository::new(db.connection.clone());
        let peer_repo = PeerRepository::new(db.connection.clone());

        let llm = LlmClient::new(&config.openrouter_api_key, &config.openrouter_model)?;

        let bot = TelegramBot::new(
            config.report_token.clone(),
            config.report_chat_id.chat_id,
            config.report_chat_id.thread_id,
        );

        Ok(Self {
            message_repo,
            peer_repo,
            llm,
            bot,
            max_chars: config.report_max_chars,
        })
    }

    pub async fn run(&self, chat_id: i64, prompt_path: &str, send: bool) -> Result<()> {
        // 1. Read the prompt.
        let prompt = fs::read_to_string(prompt_path)
            .with_context(|| format!("cannot read prompt file {prompt_path}"))?;

        // 2. Compute the window.
        let (from, to) = report_window(Local::now());

        log::info!("Report window for chat {chat_id}: {from}..{to} (unix seconds).");

        // 3. Load messages.
        let messages = self
            .message_repo
            .get_messages_between(chat_id, from, to)
            .await?;

        // Drop messages with no text (media-only); they carry no topics.
        let messages: Vec<_> = messages
            .into_iter()
            .filter(|m| !m.text.trim().is_empty())
            .collect();

        if messages.is_empty() {
            log::info!(
                "No text messages for chat {chat_id} in the report window; \
                 nothing to send. The chat must be inside the monitored folder \
                 and indexed by the reader."
            );

            return Ok(());
        }

        // 4. Resolve sender names.
        let names = self.sender_names(&messages).await?;

        // 5. Format + truncate the log.
        let log = format_log(&messages, &names);
        let log = truncate_log(log, self.max_chars);

        // 6. Build the single user message and call the model.
        let input = format!("{}\n\n{}", prompt.trim_end(), log);
        let summary = self.llm.complete(None, input).await?;

        // 7. Either print the summary or post it to the report chat.
        if send {
            for chunk in split_message(summary.trim(), 4000) {
                self.bot.send_message(&chunk).await?;
            }

            log::info!(
                "Sent report for chat {chat_id} covering {} message(s).",
                messages.len()
            );
        } else {
            println!("{}", summary.trim());
        }

        Ok(())
    }

    async fn sender_names(&self, messages: &[Message]) -> Result<HashMap<i64, String>> {
        let ids: HashSet<i64> = messages.iter().map(|m| m.sender_id).collect();
        let mut names = HashMap::new();

        for id in ids {
            let name = self
                .peer_repo
                .get_peer(id)
                .await?
                .map(|peer| peer.name)
                .unwrap_or_else(|| "Unknown".to_string());

            names.insert(id, name);
        }

        Ok(names)
    }
}

fn report_window<Tz: TimeZone>(now: DateTime<Tz>) -> (i64, i64) {
    let tz = now.timezone();
    let today = now.date_naive();
    let yesterday = today.pred_opt().expect("date underflow");

    let at_midnight = |date: NaiveDate| {
        tz.from_local_datetime(&date.and_hms_opt(0, 0, 0).expect("valid time"))
            .earliest()
            .expect("local midnight must exist")
            .timestamp()
    };

    (at_midnight(yesterday), at_midnight(today))
}

fn format_log(messages: &[Message], names: &HashMap<i64, String>) -> String {
    messages
        .iter()
        .map(|message| {
            let time = Local
                .timestamp_opt(message.timestamp, 0)
                .earliest()
                .map(|dt| dt.format("%H:%M").to_string())
                .unwrap_or_else(|| "??:??".to_string());

            let sender = names
                .get(&message.sender_id)
                .map(String::as_str)
                .unwrap_or("Unknown");

            format!("[{time}] {sender}: {}", message.text.trim())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn truncate_log(log: String, max_chars: usize) -> String {
    if max_chars == 0 {
        return log;
    }

    let total = log.chars().count();

    if total <= max_chars {
        return log;
    }

    let omitted = total - max_chars;
    let tail: String = log.chars().skip(omitted).collect();

    log::warn!(
        "Message log is {total} characters; keeping the newest {max_chars} \
         and omitting {omitted}."
    );

    format!("[... {omitted} characters omitted ...]\n{tail}")
}

fn split_message(text: &str, limit: usize) -> Vec<String> {
    if text.chars().count() <= limit {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut current = String::new();

    for line in text.lines() {
        // Hard-split a single line that is longer than the limit.
        if line.chars().count() > limit {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }

            for piece in line.chars().collect::<Vec<_>>().chunks(limit) {
                chunks.push(piece.iter().collect());
            }

            continue;
        }

        let projected = if current.is_empty() {
            line.chars().count()
        } else {
            current.chars().count() + 1 + line.chars().count()
        };

        if projected > limit {
            chunks.push(std::mem::take(&mut current));
        }

        if !current.is_empty() {
            current.push('\n');
        }

        current.push_str(line);
    }

    if !current.is_empty() {
        chunks.push(current);
    }

    if chunks.is_empty() {
        chunks.push(String::new());
    }

    chunks
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn message(id: i64, sender_id: i64, timestamp: i64, text: &str) -> Message {
        Message {
            id,
            chat_id: 1,
            sender_id,
            timestamp,
            text: text.to_string(),
            processed: 0,
            topic_id: None,
        }
    }

    /// Renders a timestamp the same way `format_log` does, without assuming a
    /// particular container timezone.
    fn expected_time(timestamp: i64) -> String {
        Local
            .timestamp_opt(timestamp, 0)
            .earliest()
            .unwrap()
            .format("%H:%M")
            .to_string()
    }

    #[test]
    fn test_report_window_utc() {
        let now = Utc.with_ymd_and_hms(2026, 11, 4, 15, 30, 0).unwrap();
        let (begin, end) = report_window(now);

        assert_eq!(end - begin, 86400);
        assert_eq!(
            begin,
            Utc.with_ymd_and_hms(2026, 11, 3, 0, 0, 0)
                .unwrap()
                .timestamp()
        );
    }

    #[test]
    fn test_format_log_includes_time_sender_and_text() {
        let timestamp = 1_700_000_000;
        let messages = vec![
            message(1, 10, timestamp, "  First topic  "),
            message(2, 20, timestamp + 60, "Second topic"),
        ];
        let names = HashMap::from([(10, "Alice".to_string()), (20, "Bob".to_string())]);

        let log = format_log(&messages, &names);

        assert_eq!(
            log,
            format!(
                "[{}] Alice: First topic\n[{}] Bob: Second topic",
                expected_time(timestamp),
                expected_time(timestamp + 60)
            )
        );
    }

    #[test]
    fn test_format_log_uses_unknown_for_missing_peer() {
        let timestamp = 1_700_000_000;
        let messages = vec![message(1, 7, timestamp, "Hello")];

        let log = format_log(&messages, &HashMap::new());

        assert_eq!(
            log,
            format!("[{}] Unknown: Hello", expected_time(timestamp))
        );
    }

    #[test]
    fn test_truncate_log_under_cap_is_unchanged() {
        let log = "short log".to_string();

        assert_eq!(truncate_log(log.clone(), 100), log);
    }

    #[test]
    fn test_truncate_log_keeps_newest_and_marks_omission() {
        let log = "0123456789".to_string();
        let truncated = truncate_log(log, 4);

        assert_eq!(truncated, "[... 6 characters omitted ...]\n6789");
    }

    #[test]
    fn test_truncate_log_keeps_newest_and_marks_omission_for_cyrillic() {
        // 10 characters, 20 bytes: the cap must count characters, not bytes.
        let log = "абвгдежзик".to_string();
        let truncated = truncate_log(log, 4);

        assert_eq!(truncated, "[... 6 characters omitted ...]\nжзик");
    }

    #[test]
    fn test_truncate_log_zero_means_unlimited() {
        let log = "0123456789".to_string();

        assert_eq!(truncate_log(log.clone(), 0), log);
    }

    #[test]
    fn test_split_message_short_text_is_one_chunk() {
        assert_eq!(split_message("hello", 10), vec!["hello".to_string()]);
    }

    #[test]
    fn test_split_message_prefers_newline_boundaries() {
        let chunks = split_message("aaaa\nbbbb\ncccc", 10);

        assert_eq!(chunks, vec!["aaaa\nbbbb".to_string(), "cccc".to_string()]);
    }

    #[test]
    fn test_split_message_hard_splits_long_line() {
        let text = "x".repeat(25);

        let chunks = split_message(&text, 10);

        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].chars().count(), 10);
        assert_eq!(chunks[1].chars().count(), 10);
        assert_eq!(chunks[2].chars().count(), 5);
        assert_eq!(chunks.concat(), text);
    }
}
