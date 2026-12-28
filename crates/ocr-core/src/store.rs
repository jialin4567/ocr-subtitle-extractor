use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::error::{OcrError, Result};
use crate::types::{BatchRecord, DedupDecision, Manifest};
use crate::{DECISIONS_FILE, MANIFEST_FILE, RESULTS_FILE};

/// 任务目录：抽帧产物、`manifest.json`、`results.jsonl`、去重决策日志。
#[derive(Debug, Clone)]
pub struct TaskStore {
    pub dir: PathBuf,
    /// 进程内共享写锁：保证 `ensure_trailing_newline` + `append` 原子序列化，避免并发 TOCTOU 竞态。
    write_lock: Arc<Mutex<()>>,
}

impl TaskStore {
    /// 新建（或复用）任务目录。
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)
            .map_err(|e| OcrError::Store(format!("无法创建任务目录 {}：{e}", dir.display())))?;
        Ok(Self {
            dir,
            write_lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn manifest_path(&self) -> PathBuf {
        self.dir.join(MANIFEST_FILE)
    }

    pub fn results_path(&self) -> PathBuf {
        self.dir.join(RESULTS_FILE)
    }

    pub fn decisions_path(&self) -> PathBuf {
        self.dir.join(DECISIONS_FILE)
    }

    pub fn has_manifest(&self) -> bool {
        self.manifest_path().is_file()
    }

    /// 原子写入：先写 `.tmp` + fsync，再 rename；文件存在即视为抽帧完整。
    pub fn save_manifest(&self, manifest: &Manifest) -> Result<()> {
        let path = self.manifest_path();
        let tmp = path.with_extension("json.tmp");
        {
            let mut f = File::create(&tmp)
                .map_err(|e| OcrError::Store(format!("写入 {} 失败：{e}", tmp.display())))?;
            serde_json::to_writer_pretty(&mut f, manifest)
                .map_err(|e| OcrError::Store(format!("序列化 manifest 失败：{e}")))?;
            f.write_all(b"\n")?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &path)
            .map_err(|e| OcrError::Store(format!("替换 {} 失败：{e}", path.display())))?;
        Ok(())
    }

    pub fn load_manifest(&self) -> Result<Manifest> {
        let path = self.manifest_path();
        let bytes = fs::read(&path)
            .map_err(|e| OcrError::Store(format!("读取 {} 失败：{e}", path.display())))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| OcrError::Store(format!("解析 {} 失败：{e}", path.display())))
    }

    /// 新跑时清空上一次的逐批结果（避免复用任务目录时误判已完成批次）。
    pub fn reset_results(&self) -> Result<()> {
        match fs::remove_file(self.results_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(OcrError::Store(format!(
                "清理 {} 失败：{e}",
                self.results_path().display()
            ))),
        }
    }

    /// 每批完成后追加一行并 fsync（断点续跑的一致性基础）。
    pub fn append_result(&self, record: &BatchRecord) -> Result<()> {
        self.append_jsonl(&self.results_path(), record)
    }

    pub fn append_decision(&self, decision: &DedupDecision) -> Result<()> {
        self.append_jsonl(&self.decisions_path(), decision)
    }

    fn append_jsonl<T: serde::Serialize>(&self, path: &Path, value: &T) -> Result<()> {
        let line = serde_json::to_string(value)
            .map_err(|e| OcrError::Store(format!("序列化记录失败：{e}")))?;
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 崩溃可能留下无换行的半截末行；先补一个换行，避免下一条记录被拼接破坏。
        ensure_trailing_newline(path)?;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| OcrError::Store(format!("打开 {} 失败：{e}", path.display())))?;
        f.write_all(line.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        Ok(())
    }

    /// 读取结果，容忍崩溃导致的半截末行（丢弃并统计），返回 `(有效记录, 丢弃行数)`。
    ///
    /// 按字节 `read_until(b'\n')` 切行，再 `from_utf8` 校验；这样半截多字节 UTF-8
    /// 末行只会被当作损坏行丢弃，不会触发 `lines()` 的 UTF-8 解码错误。
    pub fn load_results(&self) -> Result<(Vec<BatchRecord>, usize)> {
        let path = self.results_path();
        if !path.is_file() {
            return Ok((Vec::new(), 0));
        }
        let file = File::open(&path)
            .map_err(|e| OcrError::Store(format!("打开 {} 失败：{e}", path.display())))?;
        let mut reader = BufReader::new(file);
        let mut lines: Vec<Vec<u8>> = Vec::new();
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = reader
                .read_until(b'\n', &mut buf)
                .map_err(|e| OcrError::Store(format!("读取 {} 失败：{e}", path.display())))?;
            if n == 0 {
                break;
            }
            lines.push(buf.clone());
        }

        let last_non_empty = lines.iter().rposition(|l| !trim_ascii(l).is_empty());

        let mut records = Vec::new();
        let mut dropped = 0usize;
        for (index, raw) in lines.iter().enumerate() {
            let trimmed = trim_ascii(raw);
            if trimmed.is_empty() {
                continue;
            }
            let text = match std::str::from_utf8(trimmed) {
                Ok(t) => t,
                Err(e) => {
                    dropped += 1;
                    tracing::warn!(line = index + 1, error = %e, "丢弃非 UTF-8 损坏行");
                    continue;
                }
            };
            match serde_json::from_str::<BatchRecord>(text) {
                Ok(rec) => records.push(rec),
                Err(e) => {
                    dropped += 1;
                    if Some(index) == last_non_empty {
                        tracing::warn!(line = index + 1, error = %e, "丢弃崩溃遗留的半截末行，将重跑对应批次");
                    } else {
                        tracing::warn!(line = index + 1, error = %e, "丢弃损坏的 JSONL 行");
                    }
                }
            }
        }
        Ok((records, dropped))
    }
}

/// 去掉行首尾的 ASCII 空白（含 `\r`/`\n`），保留内部字节。
fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &bytes[start..end]
}

/// 若文件存在且末字节不是换行，追加一个换行，隔离崩溃遗留的半截行。
fn ensure_trailing_newline(path: &Path) -> Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(());
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(());
    }
    let mut append = OpenOptions::new().append(true).open(path)?;
    append.write_all(b"\n")?;
    append.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FrameEntry, OcrMode, Roi, SubtitleItem, VideoMeta};

    fn sample_manifest() -> Manifest {
        Manifest::new(
            VideoMeta {
                path: "a.mkv".into(),
                width: 1920,
                height: 1080,
                duration_ms: 7_200_000,
                fps: 23.976,
                bit_depth: Some(10),
                codec: Some("hevc".into()),
                pix_fmt: Some("yuv420p10le".into()),
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.85, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            crate::types::DedupMode::Iou,
            1280,
            18,
            vec![FrameEntry {
                id: 1,
                start_ms: 0,
                end_ms: 500,
                image: "frames/000001.jpg".into(),
                source: None,
            }],
        )
    }

    #[test]
    fn half_written_last_line_is_tolerated() {
        let dir = std::env::temp_dir().join(format!("ocr-store-tail-{}", std::process::id()));
        let store = TaskStore::open(&dir).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 18,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "第一".into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        // 模拟崩溃：追加半截 JSON（无换行）
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(store.results_path())
            .unwrap();
        f.write_all(b"{\"batch_index\":1,\"first_id\":19,\"ite")
            .unwrap();
        f.sync_all().unwrap();

        let (records, dropped) = store.load_results().unwrap();
        assert_eq!(records.len(), 1, "已落盘批次必须保留");
        assert_eq!(dropped, 1, "半截末行应被丢弃");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn half_written_multibyte_utf8_is_tolerated() {
        let dir = std::env::temp_dir().join(format!("ocr-store-utf8-{}", std::process::id()));
        let store = TaskStore::open(&dir).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "完整".into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        // 模拟崩溃：末行在「中」的 3 字节 UTF-8 中间被截断。
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(store.results_path())
            .unwrap();
        let mut cut = b"{\"batch_index\":1,\"items\":[{\"id\":1,\"zh\":\"".to_vec();
        cut.extend_from_slice(&"中".as_bytes()[..1]);
        f.write_all(&cut).unwrap();
        f.sync_all().unwrap();

        let (records, dropped) = store.load_results().unwrap();
        assert_eq!(records.len(), 1, "有效记录必须保留");
        assert_eq!(dropped, 1, "非 UTF-8 截断行应被丢弃");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_is_renamed_from_tmp() {
        let dir = std::env::temp_dir().join(format!("ocr-store-atomic-{}", std::process::id()));
        let store = TaskStore::open(&dir).unwrap();
        store.save_manifest(&sample_manifest()).unwrap();
        assert!(store.manifest_path().is_file());
        assert!(!dir.join("manifest.json.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_roundtrip_and_resume_flags() {
        let dir = std::env::temp_dir().join(format!("ocr-store-test-{}", std::process::id()));
        let store = TaskStore::open(&dir).unwrap();
        assert!(!store.has_manifest());
        store.save_manifest(&sample_manifest()).unwrap();
        assert!(store.has_manifest());
        assert_eq!(store.load_manifest().unwrap().frames.len(), 1);

        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "你好".into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        let (records, dropped) = store.load_results().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(dropped, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cloned_store_serializes_concurrent_appends_after_half_line() {
        let dir = std::env::temp_dir().join(format!("ocr-store-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = TaskStore::open(&dir).unwrap();
        // 先写入一条无结尾换行的半截行，触发 ensure_trailing_newline 补行分支。
        fs::write(store.results_path(), b"{\"broken\":1").unwrap();

        let workers: Vec<_> = (0..8u32)
            .map(|idx| {
                let s = store.clone();
                std::thread::spawn(move || {
                    s.append_result(&BatchRecord {
                        batch_index: idx,
                        first_id: idx + 1,
                        last_id: idx + 1,
                        mode: OcrMode::Bilingual,
                        attempts: 1,
                        items: vec![SubtitleItem {
                            id: idx + 1,
                            zh: format!("第{idx}"),
                            en: String::new(),
                        }],
                    })
                    .unwrap();
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }

        let (records, dropped) = store.load_results().unwrap();
        assert_eq!(dropped, 1, "仅首行半截残片应被丢弃");
        assert_eq!(records.len(), 8, "并发写入的 8 条记录不得互相拼接或丢失");
        let _ = fs::remove_dir_all(&dir);
    }
}
