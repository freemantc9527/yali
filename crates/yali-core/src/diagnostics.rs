//! 最终图片处理错误的本地记录；与缓存分离，写入失败不得替换业务错误。
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 64 * 1024;

fn bounded_tail(text: &str) -> (String, bool) {
    if text.len() <= MAX_TEXT_BYTES {
        return (text.to_owned(), false);
    }
    let mut start = text.len() - MAX_TEXT_BYTES;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_owned(), true)
}

/// 保留完整引擎上下文供最终失败落盘；Display 继续只展示 stderr 尾部。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EngineFailure {
    program: String,
    args: Vec<String>,
    exit_code: Option<i32>,
    stderr: String,
    stderr_truncated: bool,
}

impl EngineFailure {
    pub(crate) fn new(program: &Path, args: &[String], code: Option<i32>, stderr: &str) -> Self {
        let (stderr, stderr_truncated) = bounded_tail(stderr);
        Self {
            program: program.to_string_lossy().into_owned(),
            args: args.to_vec(),
            exit_code: code,
            stderr,
            stderr_truncated,
        }
    }
}

impl std::fmt::Display for EngineFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tail = self
            .stderr
            .lines()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        write!(f, "引擎 {}: {}", self.program, tail)
    }
}

impl std::error::Error for EngineFailure {}

/// 调用方只在向用户报告失败时记录一次；不记录图片内容或环境变量。
pub fn record_error(
    operation: &str,
    input: &Path,
    profile: Option<&crate::Profile>,
    error: &anyhow::Error,
) {
    let result = (|| -> anyhow::Result<()> {
        let (message, truncated) = bounded_tail(&format!("{error:#}"));
        let metadata = fs::metadata(input).ok();
        let event = serde_json::json!({
            "timestampUnixMs": SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
            "version": crate::CORE_VERSION,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "pid": std::process::id(),
            "operation": operation,
            "input": input.to_string_lossy(),
            "canonicalInput": input.canonicalize().ok().map(|p| p.to_string_lossy().into_owned()),
            "cwd": std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned()),
            "inputBytes": metadata.as_ref().map(|m| m.len()),
            "inputModifiedUnixMs": metadata.and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|t| t.as_millis()),
            "profile": profile,
            "error": message,
            "errorTruncated": truncated,
            "engine": error.downcast_ref::<EngineFailure>(),
        });
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        append(&crate::data::root()?.join("logs"), &line, MAX_FILE_BYTES)
    })();
    if let Err(log_error) = result {
        eprintln!("错误日志写入失败：{log_error:#}");
    }
}

fn append(directory: &Path, line: &[u8], limit: u64) -> anyhow::Result<()> {
    fs::create_dir_all(directory)?;
    // 独立锁文件跨追加句柄和轮转保持有效，也覆盖 GUI 与 CLI 的并行写入。
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(".errors.lock"))?;
    lock.lock()?;
    let path = directory.join("errors.jsonl");
    if fs::metadata(&path)
        .is_ok_and(|m| m.len() > 0 && m.len().saturating_add(line.len() as u64) > limit)
    {
        fs::rename(&path, directory.join("errors.previous.jsonl"))?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line)?;
    file.sync_data()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "yali-errors-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn concurrent_records_remain_complete_json_lines() {
        let directory = test_dir("concurrent");
        let threads: Vec<_> = (0..8)
            .map(|worker| {
                let directory = directory.clone();
                std::thread::spawn(move || {
                    for index in 0..20 {
                        let mut line = serde_json::to_vec(&serde_json::json!({
                            "worker": worker, "index": index, "error": "中文路径\n错误详情",
                        }))
                        .unwrap();
                        line.push(b'\n');
                        append(&directory, &line, MAX_FILE_BYTES).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let records: Vec<serde_json::Value> = fs::read_to_string(directory.join("errors.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 160);
        let unique: std::collections::HashSet<_> = records
            .iter()
            .map(|r| (r["worker"].as_u64().unwrap(), r["index"].as_u64().unwrap()))
            .collect();
        assert_eq!(unique.len(), 160);
        assert!(records.iter().all(|r| r["error"] == "中文路径\n错误详情"));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rotation_retains_current_and_previous_file() {
        let directory = test_dir("rotation");
        for id in 0..4 {
            append(&directory, format!("{{\"id\":{id}}}\n").as_bytes(), 10).unwrap();
        }
        assert_eq!(
            fs::read_to_string(directory.join("errors.jsonl")).unwrap(),
            "{\"id\":3}\n"
        );
        assert_eq!(
            fs::read_to_string(directory.join("errors.previous.jsonl")).unwrap(),
            "{\"id\":2}\n"
        );
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 3);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn engine_context_preserves_stderr_and_truncates_on_utf8_boundary() {
        let args = vec!["中文 空格/图片.png".into()];
        let stderr = "first\nsecond\nthird\nfourth\nfifth\n中文错误";
        let error = anyhow::Error::new(crate::engines::registry::EngineExit(Some(99))).context(
            EngineFailure::new(Path::new("pngquant"), &args, Some(99), stderr),
        );
        assert_eq!(
            error
                .downcast_ref::<crate::engines::registry::EngineExit>()
                .unwrap()
                .0,
            Some(99)
        );
        let engine = serde_json::to_value(error.downcast_ref::<EngineFailure>().unwrap()).unwrap();
        assert_eq!(engine["stderr"], stderr);
        assert_eq!(engine["args"][0], args[0]);
        assert!(!engine["stderrTruncated"].as_bool().unwrap());
        let large = "中文".repeat(MAX_TEXT_BYTES);
        let (tail, truncated) = bounded_tail(&large);
        assert!(truncated);
        assert!(tail.len() <= MAX_TEXT_BYTES);
        assert!(large.ends_with(&tail));
        assert!(tail.ends_with("中文"));
    }
}
