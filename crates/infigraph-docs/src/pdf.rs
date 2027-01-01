//! Index-time document conversion. One lazy, serialized model process per indexing pass.
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

use crate::extract::ExtractedDoc;

const SCRIPT: &str = include_str!("pdf_worker.py");
const MAX_RESPONSE: u64 = 1024 * 1024;

pub(crate) struct Pipeline {
    mode: String,
    revision: String,
    worker: Mutex<Option<Worker>>,
}

impl Pipeline {
    pub fn native() -> Self {
        Self {
            mode: "native".into(),
            revision: String::new(),
            worker: Mutex::new(None),
        }
    }

    pub fn new() -> Result<Self> {
        let mode = std::env::var("INFIGRAPH_PDF_MODE").unwrap_or_else(|_| "auto".into());
        ensure!(
            matches!(mode.as_str(), "native" | "auto" | "ocr" | "docling"),
            "unknown INFIGRAPH_PDF_MODE: {mode}"
        );
        let revision = std::env::var("INFIGRAPH_PDF_REVISION").unwrap_or_default();
        Ok(Self {
            mode,
            revision,
            worker: Mutex::new(None),
        })
    }

    pub fn hash(&self, bytes: &[u8], ext: &str) -> String {
        let mut h = Sha256::new();
        if ext == "pdf" || self.mode != "native" {
            if ext == "pdf" {
                h.update(b"pdf-pages-v1\0");
            } else {
                h.update(b"document-v1\0");
                h.update(ext);
            }
            h.update(&self.mode);
            if self.mode != "native" {
                h.update(SCRIPT);
                h.update(self.revision.as_bytes());
                h.update([0]);
            }
        }
        h.update(bytes);
        format!("{:x}", h.finalize())
    }

    fn request(&self, path: &Path, page: usize, mode: &str) -> Result<String> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| anyhow::anyhow!("worker unavailable"))?;
        if guard.is_none() {
            *guard = Some(Worker::start()?);
        }
        let result = guard.as_mut().unwrap().convert(path, page, mode);
        if result.is_err() {
            *guard = None;
        }
        result
    }

    pub fn convert_document(&self, bytes: &[u8], ext: &str) -> Result<Option<String>> {
        if self.mode == "native" || ext == "pdf" {
            return Ok(None);
        }
        ensure!(
            bytes.len() <= 64 * 1024 * 1024,
            "worker size limit exceeded"
        );
        let mut file = tempfile::Builder::new()
            .suffix(&format!(".{ext}"))
            .tempfile()?;
        file.write_all(bytes)?;
        self.request(file.path(), 0, "document").map(Some)
    }

    pub fn enrich(&self, bytes: &[u8], doc: &mut ExtractedDoc) -> Result<()> {
        if self.mode == "native" || doc.page_count.is_none() {
            return Ok(());
        }
        ensure!(
            bytes.len() <= 64 * 1024 * 1024,
            "worker size limit exceeded"
        );
        let mut snapshot = tempfile::Builder::new().suffix(".pdf").tempfile()?;
        snapshot.write_all(bytes)?;
        if self.mode == "auto" {
            let count = self
                .request(snapshot.path(), 0, "pdf-info")?
                .parse::<usize>()?;
            ensure!(Some(count) == doc.page_count, "PDF page counts disagree");
        }
        let mut pages = Vec::new();
        let mut failed = false;
        for (i, original) in doc.text.split('\x0c').enumerate() {
            let mut text = original.to_owned();
            let sparse = original
                .chars()
                .filter(|c| c.is_alphanumeric())
                .take(48)
                .count()
                < 48;
            let run = |mode: &str| -> Result<String> {
                ensure!(i < 512, "worker page limit exceeded");
                self.request(snapshot.path(), i + 1, mode)
            };
            let mut apply = |mode: &str, text: &mut String| match run(mode) {
                Ok(value) if !value.trim().is_empty() => *text = value,
                Ok(_) => (),
                Err(e) => {
                    failed = true;
                    eprintln!("[docs] PDF page {} ({mode}): {e:#}", i + 1);
                }
            };
            if self.mode == "docling" {
                apply("docling", &mut text);
            } else {
                if sparse {
                    apply("ocr", &mut text);
                }
                if self.mode == "auto" && looks_tabular(&text) {
                    apply("table", &mut text);
                }
            }
            pages.push(text);
        }
        doc.text = pages.join("\x0c");
        if doc.title.is_none() {
            doc.title = doc
                .text
                .split(['\n', '\x0c'])
                .find(|s| !s.trim().is_empty())
                .map(String::from);
        }
        ensure!(!failed, "partial PDF extraction, retrying next index");
        Ok(())
    }
}

fn looks_tabular(text: &str) -> bool {
    text.lines()
        .filter(|line| {
            let line = line.trim();
            line.contains('\t')
                || line.matches("  ").count() >= 2
                || (line.len() < 100
                    && line.split_whitespace().next().is_some_and(|word| {
                        word.starts_with("0x") || word.chars().all(|c| c.is_ascii_digit())
                    }))
        })
        .take(3)
        .count()
        >= 3
}

struct Worker {
    child: Child,
    replies: mpsc::Receiver<String>,
}

impl Worker {
    fn start() -> Result<Self> {
        let setting = |key: &str, relative: &str| -> Result<PathBuf> {
            let path = std::env::var_os(key)
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::home_dir()
                        .map(|home| home.join(".local/share/infigraph-pdf").join(relative))
                })
                .with_context(|| format!("set {key}"))?;
            ensure!(
                path.is_absolute() && path.exists(),
                "{key} requires an existing absolute path"
            );
            Ok(path)
        };
        let python = setting(
            "INFIGRAPH_PDF_PYTHON",
            if cfg!(windows) {
                "venv/Scripts/python.exe"
            } else {
                "venv/bin/python"
            },
        )?;
        let models = setting("INFIGRAPH_PDF_MODELS", "models")?;
        let mut child = Command::new(python)
            .args(["-I", "-u", "-c", SCRIPT])
            .env("INFIGRAPH_PDF_MODELS", &models)
            .current_dir(models)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let (tx, replies) = mpsc::sync_channel(1);
        std::thread::spawn(move || loop {
            let mut line = String::new();
            match out.by_ref().take(MAX_RESPONSE).read_line(&mut line) {
                Ok(n) if n > 0 && line.ends_with('\n') => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                _ => break,
            }
        });
        Ok(Self { child, replies })
    }

    fn convert(&mut self, path: &Path, page: usize, mode: &str) -> Result<String> {
        let input = self.child.stdin.as_mut().unwrap();
        writeln!(input, "{}", serde_json::to_string(&(path, page, mode))?)?;
        let line = self.replies.recv_timeout(Duration::from_secs(90))?;
        let response: serde_json::Value = serde_json::from_str(&line)?;
        if let Some(error) = response["error"].as_str() {
            anyhow::bail!("{error}")
        }
        Ok(response["text"]
            .as_str()
            .context("invalid worker response")?
            .to_owned())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        for _ in 0..40 {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extraction_settings_invalidate_all_documents() -> Result<()> {
        let mut p = Pipeline::new()?;
        if std::env::var_os("INFIGRAPH_PDF_MODE").is_none() {
            assert_eq!(p.mode, "auto");
        }
        p.mode = "native".into();
        let text = p.hash(b"abc", "md");
        let pdf = p.hash(b"abc", "pdf");
        p.mode = "auto".into();
        let auto = p.hash(b"abc", "pdf");
        assert_ne!(pdf, auto);
        p.revision.push('x');
        assert_ne!(auto, p.hash(b"abc", "pdf"));
        assert_ne!(text, p.hash(b"abc", "md"));
        assert_ne!(p.hash(b"abc", "txt"), p.hash(b"abc", "md"));
        assert!(looks_tabular("Code  Name\n12 alpha\n13 beta\n14 gamma"));
        assert!(!looks_tabular("See section 3.1 for details."));
        Ok(())
    }
}
