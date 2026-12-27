// SPDX-License-Identifier: MPL-2.0
//! Local speech. Only plain text goes down the child's stdin. Each short
//! passage can be interrupted and replayed without a temporary audio file.
use super::{read::line_language, selection::Span, Session, ViewerWindow};
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    io::{self, Write},
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Weak,
    },
};
use wathaeq_core::Document;

type Message = (&'static str, &'static str);
const READING: Message = ("Reading aloud", "القراءة بصوت عالٍ");
const PAUSED: Message = ("Reading paused", "توقفت القراءة مؤقتًا");
const STOPPED: Message = ("Reading stopped", "توقفت القراءة");
const DONE: Message = ("Finished reading", "انتهت القراءة");
const EMPTY: Message = ("No text to read", "لا يوجد نص للقراءة");
const FAILED: Message = (
    "Cannot play speech. Check the system voice and audio output.",
    "تعذّر تشغيل الصوت. تحقّق من صوت النظام ومخرج الصوت.",
);
const ARABIC: Message = (
    "No Arabic voice available. Install an Arabic voice.",
    "لا يتوفر صوت عربي. ثبّت صوتًا عربيًا.",
);

struct Passage {
    text: String,
    language: &'static str,
}

// Bound the amount repeated after a pause, even on PDFs without line breaks.
fn passages(input: &str) -> Vec<Passage> {
    let mut out = Vec::new();
    let mut language = "en";
    for line in input.lines() {
        let detected = line_language(line);
        if !detected.is_empty() {
            language = detected;
        }
        let mut rest = line.trim();
        while !rest.is_empty() {
            let end = rest.char_indices().nth(120).map_or(rest.len(), |(i, _)| {
                rest[..i].rfind(char::is_whitespace).unwrap_or(i)
            });
            out.push(Passage {
                text: rest[..end].trim_end().to_owned(),
                language,
            });
            rest = rest[end..].trim_start();
        }
    }
    out
}

#[derive(Default)]
struct Voices {
    #[cfg(target_os = "macos")]
    list: String,
}

impl Voices {
    fn installed() -> Self {
        #[cfg(target_os = "macos")]
        {
            let list = Command::new("/usr/bin/say")
                .args(["-v", "?"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            Self { list }
        }
        #[cfg(not(target_os = "macos"))]
        Self::default()
    }

    #[cfg(target_os = "macos")]
    fn command(&self, language: &str, rate: i32) -> Result<Command, Message> {
        let voice = mac_voice(&self.list, language).ok_or(if language == "ar" {
            ARABIC
        } else {
            FAILED
        })?;
        let mut cmd = Command::new("/usr/bin/say");
        cmd.args(["-v", voice, "-r", &(175 + rate * 20).to_string()]);
        Ok(cmd)
    }

    #[cfg(windows)]
    fn command(&self, language: &str, rate: i32) -> Result<Command, Message> {
        use std::os::windows::process::CommandExt;
        let root = std::env::var_os("SystemRoot").ok_or(FAILED)?;
        let mut cmd = Command::new(
            std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
        );
        cmd.creation_flags(0x08000000);
        // Only internal language codes and a bounded integer enter this script.
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &format!(r#"
            $ErrorActionPreference = 'Stop'
            Add-Type -AssemblyName System.Speech
            $s = New-Object System.Speech.Synthesis.SpeechSynthesizer
            $voice = $s.GetInstalledVoices() | Where-Object {{ $_.Enabled -and $_.VoiceInfo.Culture.TwoLetterISOLanguageName -eq '{language}' }} | Select-Object -First 1
            if (!$voice) {{ exit 3 }}
            $s.SelectVoice($voice.VoiceInfo.Name)
            $s.Rate = {rate}
            [Console]::InputEncoding = [Text.Encoding]::UTF8
            $s.Speak([Console]::In.ReadToEnd())
        "#)]);
        Ok(cmd)
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn command(&self, language: &str, rate: i32) -> Result<Command, Message> {
        let mut cmd = Command::new("espeak-ng");
        cmd.args([
            "--stdin",
            "-b",
            "1",
            "-v",
            language,
            "-s",
            &(175 + rate * 20).to_string(),
        ]);
        Ok(cmd)
    }
}

#[cfg(any(test, target_os = "macos"))]
fn mac_voice<'a>(list: &'a str, language: &str) -> Option<&'a str> {
    let locale = format!(" {language}_");
    list.lines().find_map(|line| {
        let (name, _) = line.split('#').next()?.split_once(&locale)?;
        Some(name.trim())
    })
}

struct Playing(Child);
impl Drop for Playing {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(mut command: Command, text: &str) -> io::Result<Playing> {
    let mut child = Playing(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    if let Some(mut pipe) = child.0.stdin.take() {
        writeln!(pipe, "{text}")?;
    }
    Ok(child)
}

struct Book {
    passages: Vec<Passage>,
    voices: Voices,
}

struct Reader {
    doc: Weak<Document>,
    cancel: Arc<AtomicBool>,
    ready: mpsc::Receiver<Book>,
    book: Option<Book>,
    at: usize,
    rate: i32,
    playing: Option<Playing>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Reader {
    fn new(session: &Session, page: usize) -> io::Result<Self> {
        let span = session.selection.unwrap_or(Span {
            from: (page, 0),
            to: (page, usize::MAX),
        });
        let doc = session.doc.clone();
        let weak = Arc::downgrade(&doc);
        let cancel = Arc::new(AtomicBool::new(false));
        let stopped = cancel.clone();
        let (send, ready) = mpsc::channel();
        std::thread::Builder::new()
            .name("speech".into())
            .spawn(move || {
                if let Some((text, _, _)) = span.text(&doc, || !stopped.load(Ordering::Relaxed)) {
                    let _ = send.send(Book {
                        passages: passages(&text),
                        voices: Voices::installed(),
                    });
                }
            })?;
        Ok(Self {
            doc: weak,
            cancel,
            ready,
            book: None,
            at: 0,
            rate: 0,
            playing: None,
        })
    }

    fn control(&mut self, action: &str) {
        self.playing = None;
        match action {
            "next" => self.at = self.at.saturating_add(1),
            "previous" => self.at = self.at.saturating_sub(1),
            "faster" => self.rate = (self.rate + 1).min(4),
            "slower" => self.rate = (self.rate - 1).max(-4),
            _ => {}
        }
    }

    fn tick(&mut self) -> Result<(), Message> {
        if self.book.is_none() {
            match self.ready.try_recv() {
                Ok(book) => self.book = Some(book),
                Err(mpsc::TryRecvError::Empty) => return Ok(()),
                Err(_) => return Err(FAILED),
            }
        }
        let book = self.book.as_ref().ok_or(FAILED)?;
        if book.passages.is_empty() {
            return Err(EMPTY);
        }
        if let Some(child) = &mut self.playing {
            let Some(status) = child.0.try_wait().map_err(|_| FAILED)? else {
                return Ok(());
            };
            if !status.success() {
                let arabic = book.passages[self.at].language == "ar";
                return Err(if arabic && (!cfg!(windows) || status.code() == Some(3)) {
                    ARABIC
                } else {
                    FAILED
                });
            }
            self.playing = None;
            self.at += 1;
        }
        let part = book.passages.get(self.at).ok_or(DONE)?;
        let cmd = book.voices.command(part.language, self.rate)?;
        self.playing = Some(start(cmd, &part.text).map_err(|err| {
            if part.language == "ar" && err.kind() == io::ErrorKind::NotFound {
                ARABIC
            } else {
                FAILED
            }
        })?);
        Ok(())
    }
}

pub(crate) fn bind(win: &ViewerWindow, state: &Rc<RefCell<Session>>) {
    win.set_speaking(false);
    win.set_speech_paused(false);
    let weak = win.as_weak();
    let state = state.clone();
    let reader = RefCell::new(None::<Reader>);
    win.on_speech(move |action| {
        let Some(w) = weak.upgrade() else { return };
        let mut current = reader.borrow_mut();
        let action = action.as_str();
        let mut paused = w.get_speech_paused();
        let message = if let Some(r) = current.as_mut() {
            if action == "stop" || !std::ptr::eq(r.doc.as_ptr(), Arc::as_ptr(&state.borrow().doc)) {
                *current = None;
                STOPPED
            } else if action == "tick" {
                if paused {
                    return;
                }
                match r.tick() {
                    Ok(()) => return,
                    Err(message) => {
                        *current = None;
                        message
                    }
                }
            } else {
                r.control(action);
                if action == "play" {
                    paused = !paused;
                }
                if paused {
                    PAUSED
                } else {
                    READING
                }
            }
        } else if action == "play" && w.get_pages() > 0 {
            match Reader::new(&state.borrow(), (w.get_current_page() - 1).max(0) as usize) {
                Ok(r) => {
                    *current = Some(r);
                    READING
                }
                Err(_) => FAILED,
            }
        } else {
            return;
        };
        w.set_speaking(current.is_some());
        w.set_speech_paused(current.is_some() && paused);
        w.set_status(if w.get_rtl() { message.1 } else { message.0 }.into());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_follows_the_text_and_numbers_keep_the_last_voice() {
        let parts = passages("Hello\nمرحبا\n123\n\nGoodbye");
        assert_eq!(
            parts.iter().map(|p| p.language).collect::<Vec<_>>(),
            ["en", "ar", "ar", "en"]
        );
        assert!(passages(" \n\t").is_empty());
        let long = "س".repeat(301);
        let parts = passages(&long);
        assert_eq!(parts.len(), 3);
        assert_eq!(
            parts.iter().map(|p| p.text.as_str()).collect::<String>(),
            long
        );
    }

    #[test]
    fn selection_overrides_the_page_and_controls_stay_in_range() {
        let mut session =
            Session::open(include_bytes!("../../docs/samples/agreement-en.pdf").to_vec()).unwrap();
        let mut reader = Reader::new(&session, 0).unwrap();
        let page = reader.ready.recv().unwrap();
        assert!(page.passages.len() > 1);
        reader.control("previous");
        assert_eq!(reader.at, 0);
        reader.control("next");
        assert_eq!(reader.at, 1);
        for _ in 0..10 {
            reader.control("faster");
        }
        assert_eq!(reader.rate, 4);
        for _ in 0..10 {
            reader.control("slower");
        }
        assert_eq!(reader.rate, -4);

        let text = &session.doc.page_text(0).unwrap().text;
        let word = text.split_whitespace().next().unwrap().to_owned();
        let start = text.find(&word).unwrap();
        session.selection = Some(Span {
            from: (0, start),
            to: (0, start + word.len()),
        });
        let selected = Reader::new(&session, 1).unwrap().ready.recv().unwrap();
        assert_eq!(selected.passages.len(), 1);
        assert_eq!(selected.passages[0].text, word);
    }

    #[test]
    fn installed_voice_must_match_the_language() {
        let english = "Alex    en_US    # sample ar_SA";
        assert_eq!(mac_voice(english, "ar"), None);
        assert_eq!(
            mac_voice("Voice Name    ar_SA   # sample", "ar"),
            Some("Voice Name")
        );
    }

    #[test]
    fn speech_is_data_and_never_a_command_argument() {
        let voices = Voices {
            #[cfg(target_os = "macos")]
            list: "Maged    ar_SA    # sample".into(),
        };
        let cmd = voices.command("ar", 1).unwrap();
        let args: Vec<_> = cmd.get_args().map(|s| s.to_string_lossy()).collect();
        #[cfg(windows)]
        assert!(args
            .iter()
            .any(|a| a.contains("ReadToEnd") && a.contains("'ar'")));
        #[cfg(target_os = "macos")]
        assert!(args.iter().any(|a| a == "Maged"));
        #[cfg(not(any(windows, target_os = "macos")))]
        assert!(args.iter().any(|a| a == "--stdin") && args.iter().any(|a| a == "ar"));
    }
}
