use std::fmt;
use std::io;
#[cfg(feature = "paging")]
use std::path::PathBuf;
#[cfg(feature = "paging")]
use std::process::{Child, Command, Stdio};
#[cfg(feature = "paging")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "paging")]
use std::sync::Arc;
#[cfg(feature = "paging")]
use std::thread::{spawn, JoinHandle};
#[cfg(feature = "paging")]
use std::time::{SystemTime, UNIX_EPOCH};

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
}

/// Whether the builtin pager should start with line wrapping enabled.
///
/// `--wrap=never` / `-S` map to [`WrappingMode::NoWrapping(true)`](WrappingMode::NoWrapping).
/// Auto mode can also disable wrapping (`NoWrapping(false)`), for example with `--style=plain`.
#[cfg(feature = "paging")]
fn builtin_pager_starts_with_wrapping(wrapping_mode: WrappingMode) -> bool {
    !matches!(wrapping_mode, WrappingMode::NoWrapping(_))
}

/// Toggle tracked wrap state and return the minus event that applies it.
///
/// `InputEvent::HorizontalScroll(val)` sets minus line wrapping to `val`.
#[cfg(feature = "paging")]
fn toggle_builtin_pager_wrap(wrapping: &AtomicBool) -> minus::input::InputEvent {
    let previously_wrapping = wrapping.fetch_xor(true, Ordering::SeqCst);
    minus::input::InputEvent::HorizontalScroll(!previously_wrapping)
}

#[cfg(feature = "paging")]
impl BuiltinPager {
    fn new(wrapping_mode: WrappingMode) -> Result<Self> {
        let pager = minus::Pager::new();

        let wrap_lines = builtin_pager_starts_with_wrapping(wrapping_mode);
        if !wrap_lines {
            // `horizontal_scroll(true)` disables wrapping so long lines can be scrolled.
            pager.horizontal_scroll(true)?;
        }
        let wrapping = Arc::new(AtomicBool::new(wrap_lines));

        let mut input_register = minus::input::HashedEventRegister::default();
        minus::input::generate_default_bindings(&mut input_register);
        input_register.add_key_events(&["home"], |_, _| {
            minus::input::InputEvent::UpdateUpperMark(0)
        });
        input_register.add_key_events(&["end"], |_, _| {
            minus::input::InputEvent::UpdateUpperMark(usize::MAX)
        });

        // `S` toggles wrapping. `w` is left alone: in `less`, `w` scrolls back one window.
        // Keep Ctrl+H in sync with the same tracked state so the two bindings cannot drift
        // apart. Default minus already toggles on Ctrl+H, but bat cannot read minus's
        // crate-private wrap flag.
        let wrapping_for_s = wrapping.clone();
        input_register.add_key_events(&["S"], move |_, _| {
            toggle_builtin_pager_wrap(&wrapping_for_s)
        });
        input_register.add_key_events(&["c-h", "c-s-h"], move |_, _| {
            toggle_builtin_pager_wrap(&wrapping)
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
        Ok(Self { pager, handle })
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

/// An external pager process. `less` can own wrapping, so bat may leave lines unwrapped
/// and bind `S` to toggle chop-long-lines.
#[cfg(feature = "paging")]
#[derive(Debug)]
pub struct ExternalPager {
    child: Child,
    defers_wrapping: bool,
    lesskey_path: Option<PathBuf>,
}

#[derive(Debug)]
pub enum OutputType {
    #[cfg(feature = "paging")]
    Pager(ExternalPager),
    #[cfg(feature = "paging")]
    BuiltinPager(BuiltinPager),
    Stdout(io::Stdout),
}

/// Whether a less argument selects a key file.
///
/// Recognizes `-k FILE`, `-kFILE`, a short cluster that includes `k` (which takes the
/// rest of the cluster or the next argument as the filename), and `--lesskey*`.
#[cfg(feature = "paging")]
fn less_arg_sets_key_file(arg: &str) -> bool {
    if arg.starts_with("--lesskey") {
        return true;
    }
    if let Some(shorts) = arg.strip_prefix('-') {
        if !shorts.starts_with('-') {
            return shorts.contains('k');
        }
    }
    false
}

/// Whether any less argument selects a key file.
#[cfg(feature = "paging")]
fn less_args_set_key_file<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .any(|arg| less_arg_sets_key_file(arg.as_ref()))
}

/// Whether `$LESS` selects a key file. The value itself is left unchanged.
#[cfg(feature = "paging")]
fn less_env_sets_key_file(less: &str) -> bool {
    match shell_words::split(less) {
        Ok(args) => less_args_set_key_file(args),
        // An unparseable value might still contain a key-file option. Leave the
        // user's less configuration alone rather than installing bat's binding.
        Err(_) => less.contains("-k") || less.contains("--lesskey"),
    }
}

/// A lesskey binding for `S`, either compiled for `-k` or source for `--lesskey-src`.
#[cfg(feature = "paging")]
enum LessWrapToggleKey {
    Binary(PathBuf),
    Source(PathBuf),
}

#[cfg(feature = "paging")]
impl LessWrapToggleKey {
    fn path(&self) -> &PathBuf {
        match self {
            Self::Binary(path) | Self::Source(path) => path,
        }
    }
}

/// Build a lesskey file that binds `S` to toggle chop-long-lines.
///
/// `^P` in the extra string suppresses the "press RETURN" prompt so one keypress toggles.
/// `-k` requires a compiled lesskey file. `less` 590+ can take the source with `--lesskey-src`.
#[cfg(feature = "paging")]
fn write_less_wrap_toggle_key(less_version: Option<&LessVersion>) -> Option<LessWrapToggleKey> {
    // BusyBox `less` does not accept `-k`. A successful GNU `lesskey` compile must not
    // produce a key file that would then be passed to BusyBox.
    if less_version == Some(&LessVersion::BusyBox) {
        return None;
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let source_path =
        std::env::temp_dir().join(format!("bat-lesskey-{}-{}", std::process::id(), stamp));
    // toggle-option extra string: Ctrl-P, then the short option letter S.
    let source = b"#command\nS toggle-option \x10S\n";
    if std::fs::write(&source_path, source).is_err() {
        return None;
    }

    let compiled_path = source_path.with_extension("bin");
    let compiled = Command::new("lesskey")
        .arg("-o")
        .arg(&compiled_path)
        .arg(&source_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()
        .filter(|status| status.success() && compiled_path.exists());

    if compiled.is_some() {
        let _ = std::fs::remove_file(&source_path);
        return Some(LessWrapToggleKey::Binary(compiled_path));
    }

    // `--lesskey-src` was added in less 590. Do not pass a source file to `-k`.
    match less_version {
        Some(LessVersion::Less(version)) if *version >= 590 => {
            Some(LessWrapToggleKey::Source(source_path))
        }
        _ => {
            let _ = std::fs::remove_file(&source_path);
            None
        }
    }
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

        let mut p = Command::new(&resolved_path);
        let args = pager.args;
        let mut defers_wrapping = false;
        let mut lesskey_path = None;

        if pager.kind == PagerKind::Less {
            // less needs to be called with the '-R' option in order to properly interpret the
            // ANSI color sequences printed by bat. If someone has set PAGER="less -F", we
            // therefore need to overwrite the arguments and add '-R'.
            //
            // We only do this for PAGER (as it is not specific to 'bat'), not for BAT_PAGER
            // or bats '--pager' command line option.
            let replace_arguments_to_less = pager.source == PagerSource::EnvVarPager;
            let less_version = retrieve_less_version(&pager.bin);
            // `--` ends less options. Arguments bat appends after that terminator would be
            // opened as filenames instead of being read as options.
            let preserved_args = !(args.is_empty() || replace_arguments_to_less);
            let option_end = if preserved_args {
                args.iter()
                    .position(|arg| arg == "--")
                    .unwrap_or(args.len())
            } else {
                0
            };
            // When bat replaces PAGER arguments, a user `-k` in that string is not passed on.
            // `$LESS` is still read by less, including key-file options such as `-kFILE`.
            let user_set_lesskey = std::env::var_os("LESSKEY").is_some()
                || std::env::var_os("LESSKEYIN").is_some()
                || std::env::var("LESS")
                    .ok()
                    .is_some_and(|less| less_env_sets_key_file(&less))
                || (!replace_arguments_to_less && less_args_set_key_file(&args));

            if args.is_empty() || replace_arguments_to_less {
                p.arg("-R"); // Short version of --RAW-CONTROL-CHARS for maximum compatibility
                if single_screen_action == SingleScreenAction::Quit {
                    p.arg("-F"); // Short version of --quit-if-one-screen for compatibility
                }

                if wrapping_mode == WrappingMode::NoWrapping(true) {
                    p.arg("-S"); // Short version of --chop-long-lines for compatibility
                }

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
                p.args(&args[..option_end]);
            }
            p.env("LESSCHARSET", "UTF-8");

            #[cfg(feature = "lessopen")]
            // Ensures that 'less' does not preprocess input again if '$LESSOPEN' is set.
            p.arg("--no-lessopen");

            // Bind S when the user has not already chosen a lesskey file. `-k` is additive
            // on current less, so a user's default lesskey file is left in place.
            // Only then leave lines unwrapped, so `S` can toggle wrapping in less.
            if !user_set_lesskey {
                if let Some(key) = write_less_wrap_toggle_key(less_version.as_ref()) {
                    match &key {
                        LessWrapToggleKey::Binary(path) => {
                            p.arg("-k");
                            p.arg(path);
                        }
                        LessWrapToggleKey::Source(path) => {
                            p.arg(format!("--lesskey-src={}", path.display()));
                        }
                    }
                    lesskey_path = Some(key.path().clone());
                    defers_wrapping = true;
                }
            }
            if preserved_args {
                p.args(&args[option_end..]);
            }
        } else {
            p.args(args);
        };

        Ok(match p.stdin(Stdio::piped()).spawn() {
            Ok(child) => OutputType::Pager(ExternalPager {
                child,
                defers_wrapping,
                lesskey_path,
            }),
            Err(_) => {
                if let Some(path) = lesskey_path {
                    let _ = std::fs::remove_file(path);
                }
                crate::bat_warning!(
                    "Pager '{}' not found, outputting to stdout instead",
                    &pager.bin
                );
                OutputType::stdout()
            }
        })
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

    /// `less` and the builtin pager wrap (and can toggle wrapping) themselves, so bat
    /// must not pre-wrap the text it sends to those pagers.
    #[cfg(feature = "paging")]
    pub(crate) fn defers_wrapping(&self) -> bool {
        match self {
            OutputType::BuiltinPager(_) => true,
            OutputType::Pager(pager) => pager.defers_wrapping,
            OutputType::Stdout(_) => false,
        }
    }

    #[cfg(not(feature = "paging"))]
    pub(crate) fn defers_wrapping(&self) -> bool {
        false
    }

    pub fn handle<'a>(&'a mut self) -> Result<OutputHandle<'a>> {
        Ok(match *self {
            #[cfg(feature = "paging")]
            OutputType::Pager(ref mut pager) => OutputHandle::IoWrite(
                pager
                    .child
                    .stdin
                    .as_mut()
                    .ok_or("Could not open stdin for pager")?,
            ),
            #[cfg(feature = "paging")]
            OutputType::BuiltinPager(ref mut pager) => OutputHandle::FmtWrite(&mut pager.pager),
            OutputType::Stdout(ref mut handle) => OutputHandle::IoWrite(handle),
        })
    }
}

#[cfg(feature = "paging")]
impl Drop for OutputType {
    fn drop(&mut self) {
        match *self {
            OutputType::Pager(ref mut pager) => {
                let _ = pager.child.wait();
                if let Some(path) = pager.lesskey_path.take() {
                    let _ = std::fs::remove_file(path);
                }
            }
            OutputType::BuiltinPager(ref mut pager) => {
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

#[cfg(all(test, feature = "paging"))]
mod tests {
    use super::*;

    #[test]
    fn builtin_pager_wrap_starts_off_when_wrapping_disabled() {
        assert!(!builtin_pager_starts_with_wrapping(
            WrappingMode::NoWrapping(true)
        ));
        assert!(!builtin_pager_starts_with_wrapping(
            WrappingMode::NoWrapping(false)
        ));
    }

    #[test]
    fn builtin_pager_wrap_starts_on_for_character_and_word_wrap() {
        assert!(builtin_pager_starts_with_wrapping(WrappingMode::Character));
        assert!(builtin_pager_starts_with_wrapping(WrappingMode::Word));
    }

    #[test]
    fn toggling_wrap_flips_horizontal_scroll_event() {
        let wrapping = AtomicBool::new(true);
        assert_eq!(
            toggle_builtin_pager_wrap(&wrapping),
            minus::input::InputEvent::HorizontalScroll(false)
        );
        assert!(!wrapping.load(Ordering::SeqCst));
        assert_eq!(
            toggle_builtin_pager_wrap(&wrapping),
            minus::input::InputEvent::HorizontalScroll(true)
        );
        assert!(wrapping.load(Ordering::SeqCst));
    }

    #[test]
    fn lesskey_options_are_recognized() {
        assert!(less_arg_sets_key_file("-k"));
        assert!(less_arg_sets_key_file("-k/tmp/user.keys"));
        assert!(less_arg_sets_key_file("-Rk/tmp/user.keys"));
        assert!(less_arg_sets_key_file("--lesskey=/tmp/user.keys"));
        assert!(less_arg_sets_key_file("--lesskey-src=/tmp/user.keys"));
        assert!(!less_arg_sets_key_file("-R"));
        assert!(!less_arg_sets_key_file("-K"));
        assert!(!less_arg_sets_key_file("--RAW-CONTROL-CHARS"));
        assert!(less_args_set_key_file(["-R", "-k", "/tmp/user.keys"]));
        assert!(less_env_sets_key_file("-R -k/tmp/user.keys"));
        assert!(!less_env_sets_key_file("-R -F"));
    }

    #[test]
    fn busybox_less_does_not_get_a_wrap_toggle_key_file() {
        assert!(write_less_wrap_toggle_key(Some(&LessVersion::BusyBox)).is_none());
    }
}
