// SPDX-License-Identifier: MPL-2.0
//! A workflow is inert UTF-8 text. It cannot name files, supply a password or run a command.
use crate::{
    export_text, write_atomic_create_new, Allowed, EditSession, Error, HeaderFooterConfig, Limits,
    OverlayLayer, Protection, Result, SaveMode, SaveOptions, TextExportFormat, WatermarkConfig,
    WatermarkContent,
};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

const MAX_WORKFLOW: usize = 65536;
enum Step {
    Watermark(String),
    Header(String),
    Footer(String),
    Rotate(i32),
    Flatten,
    Optimize,
    Protect,
    Text,
}

/// A validated sequence of at most 64 steps, shared by the desktop and CLI.
pub struct Workflow {
    steps: Vec<Step>,
    source: String,
}

/// One result per input, including failures while listing a folder.
pub struct Outcome {
    pub input: PathBuf,
    pub result: std::result::Result<PathBuf, String>,
}

fn invalid(msg: &str) -> Error {
    Error::InvalidPdf(msg.into())
}

impl Workflow {
    /// One step per line or separated by a semicolon. Only final steps can change the file type or lock it.
    pub fn parse(source: &str) -> Result<Self> {
        if source.len() > MAX_WORKFLOW {
            return Err(invalid("Workflow too large / خطوات كثيرة جداً"));
        }
        let mut steps = vec![];
        for line in source
            .trim_start_matches('\u{feff}')
            .split(['\n', ';', '؛'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if steps.len() >= 64 || matches!(steps.last(), Some(Step::Protect | Step::Text)) {
                return Err(invalid("Limit to 64 steps. Put protect or export last / حتى ٦٤ خطوة، والحماية أو التصدير في النهاية"));
            }
            let (name, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let arg = arg.trim();
            let step = match (name, arg) {
                ("watermark" | "علامة", s) if !s.is_empty() => Step::Watermark(s.into()),
                ("header" | "رأس", s) if !s.is_empty() => Step::Header(s.into()),
                ("footer" | "تذييل", s) if !s.is_empty() => Step::Footer(s.into()),
                ("number" | "ترقيم", "") => Step::Footer("<<Page>> / <<TotalPages>>".into()),
                ("rotate" | "تدوير", "90" | "٩٠") => Step::Rotate(90),
                ("rotate" | "تدوير", "180" | "١٨٠") => Step::Rotate(180),
                ("rotate" | "تدوير", "270" | "٢٧٠") => Step::Rotate(270),
                ("flatten" | "تسطيح", "") => Step::Flatten,
                ("optimize" | "ضغط", "") => Step::Optimize,
                ("protect" | "حماية", "") => Step::Protect,
                ("export" | "تصدير", "text" | "نص") => Step::Text,
                _ => {
                    let number = steps.len() + 1;
                    let en = "Check the step name and arguments";
                    let ar = "راجع اسم الخطوة ومعاملاتها";
                    return Err(invalid(&format!("{number} — {en} / {ar}")));
                }
            };
            steps.push(step);
        }
        if steps.is_empty() {
            return Err(invalid("Add a step / أضف خطوة"));
        }
        Ok(Self {
            steps,
            source: source.into(),
        })
    }
    pub fn load(path: &Path) -> io::Result<String> {
        let mut s = String::new();
        fs::File::open(path)?
            .take(MAX_WORKFLOW as u64 + 1)
            .read_to_string(&mut s)?;
        Self::parse(&s).map_err(io::Error::other)?;
        Ok(s)
    }
    /// Saving edits under a new name cannot overwrite a PDF, even via an alias.
    pub fn save_new(&self, path: &Path) -> io::Result<()> {
        write_atomic_create_new(path, self.source.as_bytes())
    }
    pub fn needs_password(&self) -> bool {
        matches!(self.steps.last(), Some(Step::Protect))
    }

    fn apply(
        &self,
        path: &Path,
        password: &str,
        rtl: bool,
    ) -> std::result::Result<Vec<u8>, String> {
        if !fs::metadata(path).map_err(|e| e.to_string())?.is_file() {
            return Err("Choose a regular file / اختر ملفاً عادياً".into());
        }
        let limits = Limits::standalone();
        let mut bytes = vec![];
        fs::File::open(path)
            .and_then(|f| {
                f.take(limits.max_input_bytes as u64 + 1)
                    .read_to_end(&mut bytes)
            })
            .map_err(|e| e.to_string())?;
        let mut edit = EditSession::open(bytes, limits).map_err(|e| e.to_string())?;
        if edit.requires_decrypt_consent() {
            return Err("Encrypted PDF / ملف مشفّر".into());
        }
        let cancel = AtomicBool::new(false);
        let options = SaveOptions {
            mode: SaveMode::Compact,
            allow_decrypt: false,
        };
        for (i, step) in self.steps.iter().enumerate() {
            let mut execute = || -> Result<Option<Vec<u8>>> {
                match step {
                    Step::Watermark(s) => {
                        edit.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                            content: WatermarkContent::Text {
                                text: s.clone(),
                                font_size: 0.,
                                color: [0.4; 3],
                            },
                            ..Default::default()
                        }))?
                    }
                    Step::Header(s) | Step::Footer(s) => {
                        let mut config = HeaderFooterConfig {
                            rtl,
                            filename: path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned(),
                            footer_center: String::new(),
                            ..Default::default()
                        };
                        if matches!(step, Step::Header(_)) {
                            config.header_center = s.clone()
                        } else {
                            config.footer_center = s.clone()
                        }
                        edit.add_overlay(OverlayLayer::HeaderFooter(config))?;
                    }
                    Step::Rotate(angle) => {
                        edit.rotate_pages(&(0..edit.page_count()).collect::<Vec<_>>(), *angle)?
                    }
                    Step::Protect => {
                        // Fresh key and salts for each document, never stored in the workflow.
                        let lock = Protection::new(password, &String::new(), Allowed::default())
                            .map_err(|_| {
                                invalid(
                                    "Supply a valid opening password / أدخل كلمة مرور صالحة للفتح",
                                )
                            })?;
                        edit.protect(Some(lock))?;
                    }
                    Step::Text => {
                        return Ok(Some(
                            export_text(
                                edit.live_document()?.as_ref(),
                                None,
                                TextExportFormat::PlainText,
                            )?
                            .into_bytes(),
                        ))
                    }
                    Step::Flatten | Step::Optimize => {
                        let bytes = if matches!(step, Step::Flatten) {
                            edit.flattened(false, &cancel, &mut |_| {})?
                        } else {
                            let smaller = edit.smaller(false, &cancel, &mut |_| {})?;
                            if smaller.unclear {
                                return Err(invalid("Incomplete input / ملف غير مكتمل"));
                            }
                            smaller.bytes
                        };
                        if i + 1 == self.steps.len() {
                            return Ok(Some(bytes));
                        }
                        edit = EditSession::open(bytes, limits)?;
                    }
                }
                Ok(None)
            };
            match execute() {
                Err(e) => return Err(format!("Step {} / الخطوة {} — {e}", i + 1, i + 1)),
                Ok(Some(bytes)) => return Ok(bytes),
                Ok(None) => {}
            }
        }
        let out = edit.save_checked(options).map_err(|e| e.to_string())?;
        if out.unclear {
            return Err("Incomplete input / ملف غير مكتمل".into());
        }
        Ok(out.bytes)
    }

    /// Snapshot directory entries before writing. Each file is a separate transaction.
    pub fn run(
        &self,
        inputs: &[PathBuf],
        output: &Path,
        password: &str,
        rtl: bool,
    ) -> Vec<Outcome> {
        self.run_until(inputs, output, password, rtl, &AtomicBool::new(false))
    }

    #[tracing::instrument(skip_all, fields(steps=self.steps.len(),selections=inputs.len()))]
    pub fn run_until(
        &self,
        inputs: &[PathBuf],
        output: &Path,
        password: &str,
        rtl: bool,
        stop: &AtomicBool,
    ) -> Vec<Outcome> {
        let mut files = Vec::new();
        let mut report = Vec::new();
        for input in inputs {
            if !input.is_dir() {
                files.push(input.clone());
                continue;
            }
            let mut found = Vec::new();
            let mut error = |e: io::Error| {
                report.push(Outcome {
                    input: input.clone(),
                    result: Err(e.to_string()),
                })
            };
            match fs::read_dir(input) {
                Err(e) => error(e),
                Ok(items) => {
                    for entry in items {
                        match entry {
                            Err(e) => error(e),
                            Ok(e) => {
                                let p = e.path();
                                if p.extension().is_some_and(|s| s.eq_ignore_ascii_case("pdf"))
                                    && !p.is_dir()
                                {
                                    found.push(p)
                                }
                            }
                        }
                    }
                }
            }
            found.sort();
            files.extend(found);
        }
        let ext = if matches!(self.steps.last(), Some(Step::Text)) {
            "txt"
        } else {
            "pdf"
        };
        for input in files {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let result = std::panic::catch_unwind(|| self.apply(&input, password, rtl))
                .unwrap_or_else(|_| Err("Unexpected PDF error / خطأ غير متوقع في المستند".into()))
                .and_then(|bytes| {
                    if stop.load(std::sync::atomic::Ordering::Relaxed) {
                        return Err(Error::Cancelled.to_string());
                    }
                    fs::create_dir_all(output).map_err(|e| e.to_string())?;
                    let stem = input.file_stem().unwrap_or_default();
                    for n in 1..=10000 {
                        let mut name = stem.to_os_string();
                        name.push(if n == 1 {
                            format!("-copy.{ext}")
                        } else {
                            format!("-copy-{n}.{ext}")
                        });
                        let path = output.join(name);
                        match write_atomic_create_new(&path, &bytes) {
                            Ok(()) => return Ok(path),
                            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                            Err(e) => return Err(e.to_string()),
                        }
                    }
                    Err("No free output name / لا يوجد اسم متاح".into())
                });
            tracing::info!(
                index = report.len(),
                ok = result.is_ok(),
                "batch file finished"
            );
            report.push(Outcome { input, result });
        }
        report
    }
}
