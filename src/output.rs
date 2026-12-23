use std::fmt;
use std::io;
#[cfg(feature = "paging")]
use std::process::Child;
#[cfg(feature = "paging")]
use std::sync::{Arc, Mutex};
#[cfg(feature = "paging")]
use std::thread::{spawn, JoinHandle};

use crate::error::*;
#[cfg(feature = "paging")]
use crate::less::{retrieve_less_version, LessVersion};
#[cfg(feature = "paging")]
use crate::paging::PagingMode;
#[cfg(feature = "paging")]
use crate::wrapping::WrappingMode;

#[cfg(feature = "paging")]
pub struct BuiltinPager {
    pager: minus::Pager,
    handle: Option<JoinHandle<Result<()>>>,
    view: Arc<Mutex<PagerView>>,
}

/// Text shown by the builtin pager.
///
/// minus 5.7 crops a horizontally scrolled line at a byte offset equal to the
/// terminal width. That offset can land inside a multi-byte character, and the
/// pager thread then panics. `bat` draws box-drawing characters in the default
/// grid, so `--wrap=never` hits this on ordinary JSON and JSONL. Chop the lines
/// here and leave minus wrapping enabled, so that crop path is never used.
#[cfg(feature = "paging")]
struct PagerView {
    full: String,
    pending: String,
    cols: usize,
    wrapping: bool,
}

#[cfg(feature = "paging")]
impl BuiltinPager {
    fn new(wrapping_mode: WrappingMode) -> Result<Self> {
        let pager = minus::Pager::new();

        // `--wrap=never` / `-S` already leave lines unwrapped. Start chopped so the
        // builtin pager matches `less -S`, and `S` can turn wrapping back on.
        let wrap_lines = wrapping_mode != WrappingMode::NoWrapping(true);
        let cols = console::Term::stdout().size().1 as usize;
        let view = Arc::new(Mutex::new(PagerView {
            full: String::new(),
            pending: String::new(),
            cols: cols.max(1),
            wrapping: wrap_lines,
        }));

        let mut input_register = minus::input::HashedEventRegister::default();
        minus::input::generate_default_bindings(&mut input_register);
        input_register.add_key_events(&["home"], |_, _| {
            minus::input::InputEvent::UpdateUpperMark(0)
        });
        input_register.add_key_events(&["end"], |_, _| {
            minus::input::InputEvent::UpdateUpperMark(usize::MAX)
        });
        // `S` toggles wrapping. Keep Ctrl+H on the same state so the two keys cannot drift.
        let view_for_s = view.clone();
        let pager_for_s = pager.clone();
        input_register.add_key_events(&["S"], move |_, ps| {
            toggle_pager_wrapping(&view_for_s, &pager_for_s);
            minus::input::InputEvent::UpdateUpperMark(ps.upper_mark)
        });
        let view_for_ctrl_h = view.clone();
        let pager_for_ctrl_h = pager.clone();
        input_register.add_key_events(&["c-h", "c-s-h"], move |_, ps| {
            toggle_pager_wrapping(&view_for_ctrl_h, &pager_for_ctrl_h);
            minus::input::InputEvent::UpdateUpperMark(ps.upper_mark)
        });
        pager
            .set_input_classifier(Box::new(input_register))
            .expect("failed to set input classifier on newly created pager");

        let handle = {
            let pager = pager.clone();
            Some(spawn(move || {
                minus::dynamic_paging(pager).map_err(Error::from)
            }))
        };
        Ok(Self {
            pager,
            handle,
            view,
        })
    }

    fn flush_pending(&mut self) {
        let chunk = {
            let mut view = self.view.lock().unwrap_or_else(|err| err.into_inner());
            if view.pending.is_empty() {
                return;
            }
            let pending = std::mem::take(&mut view.pending);
            if view.wrapping {
                pending
            } else {
                chop_line(&pending, view.cols)
            }
        };
        let _ = self.pager.push_str(chunk);
    }
}

#[cfg(feature = "paging")]
fn toggle_pager_wrapping(view: &Mutex<PagerView>, pager: &minus::Pager) {
    let text = {
        let mut view = view.lock().unwrap_or_else(|err| err.into_inner());
        view.wrapping = !view.wrapping;
        displayed_text(&view)
    };
    let _ = pager.set_text(text);
}

#[cfg(feature = "paging")]
fn displayed_text(view: &PagerView) -> String {
    if view.wrapping {
        let mut text = view.full.clone();
        text.push_str(&view.pending);
        text
    } else {
        let mut text = chop_document(&view.full, view.cols);
        if !view.pending.is_empty() {
            text.push_str(&chop_line(&view.pending, view.cols));
        }
        text
    }
}

#[cfg(feature = "paging")]
fn chop_document(text: &str, cols: usize) -> String {
    let mut chopped = String::new();
    let mut rest = text;
    while let Some(newline) = rest.find('\n') {
        chopped.push_str(&chop_line(&rest[..newline], cols));
        chopped.push('\n');
        rest = &rest[newline + 1..];
    }
    if !rest.is_empty() {
        chopped.push_str(&chop_line(rest, cols));
    }
    chopped
}

/// Keep the prefix of `line` that fits in `cols` display columns.
/// Escape sequences stay intact, and a truncated styled line is reset so the
/// next line does not inherit its color.
#[cfg(feature = "paging")]
fn chop_line(line: &str, cols: usize) -> String {
    use unicode_width::UnicodeWidthChar;

    let mut chopped = String::new();
    let mut used = 0;
    let mut truncated = false;
    for sequence in crate::vscreen::EscapeSequenceIterator::new(line) {
        if truncated {
            break;
        }
        match sequence {
            crate::vscreen::EscapeSequence::Text(text) => {
                for ch in text.chars() {
                    let width = UnicodeWidthChar::width(ch).unwrap_or(0);
                    if used + width > cols {
                        truncated = true;
                        break;
                    }
                    chopped.push(ch);
                    used += width;
                }
            }
            other => chopped.push_str(other.raw()),
        }
    }
    if truncated && line.contains('\u{1b}') {
        chopped.push_str("\u{1b}[0m");
    }
    chopped
}

#[cfg(feature = "paging")]
impl fmt::Write for BuiltinPager {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let chunks = {
            let mut view = self.view.lock().unwrap_or_else(|err| err.into_inner());
            view.full.push_str(s);
            view.pending.push_str(s);
            let mut chunks = Vec::new();
            while let Some(newline) = view.pending.find('\n') {
                let line: String = view.pending.drain(..=newline).collect();
                if view.wrapping {
                    chunks.push(line);
                } else {
                    let mut chopped = chop_line(line.trim_end_matches('\n'), view.cols);
                    chopped.push('\n');
                    chunks.push(chopped);
                }
            }
            chunks
        };
        for chunk in chunks {
            self.pager.push_str(chunk).map_err(|_| fmt::Error)?;
        }
        Ok(())
    }
}

#[cfg(feature = "paging")]
impl std::fmt::Debug for BuiltinPager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltinPager")
            //.field("pager", &self.pager) /// minus::Pager doesn't implement fmt::Debug
            .field("handle", &self.handle)
            .finish()
    }
}

#[cfg(feature = "paging")]
#[derive(Debug, PartialEq)]
enum SingleScreenAction {
    Quit,
    Nothing,
}

#[derive(Debug)]
pub enum OutputType {
    #[cfg(feature = "paging")]
    Pager(Child),
    #[cfg(feature = "paging")]
    BuiltinPager(BuiltinPager),
    Stdout(io::Stdout),
}

impl OutputType {
    #[cfg(feature = "paging")]
    pub fn from_mode(
        paging_mode: PagingMode,
        wrapping_mode: WrappingMode,
        pager: Option<&str>,
    ) -> Result<Self> {
        use self::PagingMode::*;
        Ok(match paging_mode {
            Always => OutputType::try_pager(SingleScreenAction::Nothing, wrapping_mode, pager)?,
            QuitIfOneScreen => {
                OutputType::try_pager(SingleScreenAction::Quit, wrapping_mode, pager)?
            }
            _ => OutputType::stdout(),
        })
    }

    /// Try to launch the pager. Fall back to stdout in case of errors.
    #[cfg(feature = "paging")]
    fn try_pager(
        single_screen_action: SingleScreenAction,
        wrapping_mode: WrappingMode,
        pager_from_config: Option<&str>,
    ) -> Result<Self> {
        use crate::pager::{self, PagerKind, PagerSource};
        use std::process::{Command, Stdio};

        let pager_opt =
            pager::get_pager(pager_from_config).map_err(|_| "Could not parse pager command.")?;

        let pager = match pager_opt {
            Some(pager) => pager,
            None => return Ok(OutputType::stdout()),
        };

        if pager.kind == PagerKind::Bat {
            return Err(Error::InvalidPagerValueBat);
        }

        if pager.kind == PagerKind::Builtin {
            return Ok(OutputType::BuiltinPager(BuiltinPager::new(wrapping_mode)?));
        }

        let resolved_path = match grep_cli::resolve_binary(&pager.bin) {
            Ok(path) => path,
            Err(_) => {
                crate::bat_warning!(
                    "Pager '{}' not found, outputting to stdout instead",
                    pager.bin
                );
                return Ok(OutputType::stdout());
            }
        };

        let mut p = Command::new(resolved_path);
        let args = pager.args;

        if pager.kind == PagerKind::Less {
            // less needs to be called with the '-R' option in order to properly interpret the
            // ANSI color sequences printed by bat. If someone has set PAGER="less -F", we
            // therefore need to overwrite the arguments and add '-R'.
            //
            // We only do this for PAGER (as it is not specific to 'bat'), not for BAT_PAGER
            // or bats '--pager' command line option.
            let replace_arguments_to_less = pager.source == PagerSource::EnvVarPager;

            if args.is_empty() || replace_arguments_to_less {
                p.arg("-R"); // Short version of --RAW-CONTROL-CHARS for maximum compatibility
                if single_screen_action == SingleScreenAction::Quit {
                    p.arg("-F"); // Short version of --quit-if-one-screen for compatibility
                }

                if wrapping_mode == WrappingMode::NoWrapping(true) {
                    p.arg("-S"); // Short version of --chop-long-lines for compatibility
                }

                let less_version = retrieve_less_version(&pager.bin);

                // Ensures that 'less' quits together with 'bat'
                // The BusyBox version of less does not support -K
                if less_version != Some(LessVersion::BusyBox) {
                    p.arg("-K"); // Short version of '--quit-on-intr'
                }

                // Passing '--no-init' fixes a bug with '--quit-if-one-screen' in older
                // versions of 'less'. Unfortunately, it also breaks mouse-wheel support.
                //
                // See: http://www.greenwoodsoftware.com/less/news.530.html
                //
                // For newer versions (530 or 558 on Windows), we omit '--no-init' as it
                // is not needed anymore.
                if single_screen_action == SingleScreenAction::Quit {
                    match less_version {
                        None => {
                            p.arg("--no-init");
                        }
                        Some(LessVersion::Less(version))
                            if (version < 530 || (cfg!(windows) && version < 558)) =>
                        {
                            p.arg("--no-init");
                        }
                        _ => {}
                    }
                }
            } else {
                p.args(args);
            }
            p.env("LESSCHARSET", "UTF-8");

            #[cfg(feature = "lessopen")]
            // Ensures that 'less' does not preprocess input again if '$LESSOPEN' is set.
            p.arg("--no-lessopen");
        } else {
            p.args(args);
        };

        Ok(p.stdin(Stdio::piped())
            .spawn()
            .map(OutputType::Pager)
            .unwrap_or_else(|_| {
                crate::bat_warning!(
                    "Pager '{}' not found, outputting to stdout instead",
                    &pager.bin
                );
                OutputType::stdout()
            }))
    }

    pub(crate) fn stdout() -> Self {
        OutputType::Stdout(io::stdout())
    }

    #[cfg(feature = "paging")]
    pub(crate) fn is_pager(&self) -> bool {
        matches!(self, OutputType::Pager(_) | OutputType::BuiltinPager(_))
    }

    #[cfg(not(feature = "paging"))]
    pub(crate) fn is_pager(&self) -> bool {
        false
    }

    pub fn handle<'a>(&'a mut self) -> Result<OutputHandle<'a>> {
        Ok(match *self {
            #[cfg(feature = "paging")]
            OutputType::Pager(ref mut command) => OutputHandle::IoWrite(
                command
                    .stdin
                    .as_mut()
                    .ok_or("Could not open stdin for pager")?,
            ),
            #[cfg(feature = "paging")]
            OutputType::BuiltinPager(ref mut pager) => OutputHandle::FmtWrite(pager),
            OutputType::Stdout(ref mut handle) => OutputHandle::IoWrite(handle),
        })
    }
}

#[cfg(feature = "paging")]
impl Drop for OutputType {
    fn drop(&mut self) {
        match *self {
            OutputType::Pager(ref mut command) => {
                let _ = command.wait();
            }
            OutputType::BuiltinPager(ref mut pager) => {
                pager.flush_pending();
                if let Some(handle) = pager.handle.take() {
                    let _ = handle.join();
                }
            }
            OutputType::Stdout(_) => (),
        }
    }
}

pub enum OutputHandle<'a> {
    IoWrite(&'a mut dyn io::Write),
    FmtWrite(&'a mut dyn fmt::Write),
}

impl OutputHandle<'_> {
    pub fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> Result<()> {
        match self {
            Self::IoWrite(handle) => handle.write_fmt(args).map_err(Into::into),
            Self::FmtWrite(handle) => handle.write_fmt(args).map_err(Into::into),
        }
    }

    pub fn flush(&mut self) -> Result<()> {
        match self {
            Self::IoWrite(handle) => handle.flush().map_err(Into::into),
            Self::FmtWrite(_) => Ok(()),
        }
    }
}
