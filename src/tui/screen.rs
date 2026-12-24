//! Taking the terminal over and giving it back, however atom ends: an exit, a panic or a signal.
use super::*;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste, EnableFocusChange, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};

/// Whether the terminal is set up for the interface, so that it's given back exactly once.
static UP: AtomicBool = AtomicBool::new(false);

pub(crate) fn enter() -> Res<()> {
    static GUARD: std::sync::Once = std::sync::Once::new();
    GUARD.call_once(|| {
        std::panic::set_hook(Box::new(|p| {
            leave();
            eprintln!("{p}");
        }));
        #[cfg(unix)]
        signals::watch();
    });
    terminal::enable_raw_mode().map_err(|e| format!("raw mode: {e}"))?;
    UP.store(true, Relaxed);
    let mut o = std::io::stdout();
    let _ = queue!(o, EnterAlternateScreen, EnableBracketedPaste, EnableMouseCapture, EnableFocusChange);
    // Separately: terminals without the keyboard protocol (and the classic
    // Windows console) refuse it, which mustn't stop the rest.
    let _ = queue!(o, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
    let _ = o.flush();
    Ok(())
}

pub(crate) fn leave() {
    if !UP.swap(false, Relaxed) {
        return;
    }
    let mut o = std::io::stdout();
    restore(&mut o);
    let _ = o.flush();
    let _ = terminal::disable_raw_mode();
}

fn restore(o: &mut impl Write) {
    let _ = queue!(o, PopKeyboardEnhancementFlags);
    // A frame may have been cut off halfway.
    let _ = queue!(o, EndSynchronizedUpdate, DisableFocusChange, DisableMouseCapture, DisableBracketedPaste, LeaveAlternateScreen, cursor::Show);
}

#[cfg(unix)]
mod signals {
    use super::*;
    use std::mem::{MaybeUninit, zeroed};
    use std::ptr::{null, null_mut};

    /// What `restore` writes: a signal handler can't allocate or take the lock on stdout.
    pub(super) const RESTORE: &[u8] = b"\x1b[<1u\x1b[?2026l\x1b[?1004l\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[?1049l\x1b[?25h";
    /// The terminal's settings before raw mode.
    static mut COOKED: MaybeUninit<libc::termios> = MaybeUninit::uninit();

    /// Gives the terminal back before a signal ends atom. Signals the parent
    /// chose to ignore (`nohup`) stay ignored.
    pub(super) fn watch() {
        // SAFETY: runs once, before the handler that reads COOKED is installed.
        unsafe {
            if libc::tcgetattr(0, (&raw mut COOKED).cast()) != 0 {
                return;
            }
            for sig in [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGABRT] {
                let mut old: libc::sigaction = zeroed();
                if libc::sigaction(sig, null(), &mut old) != 0 || old.sa_sigaction != libc::SIG_DFL {
                    continue;
                }
                let mut new: libc::sigaction = zeroed();
                new.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
                new.sa_flags = libc::SA_RESETHAND | libc::SA_ONSTACK;
                libc::sigemptyset(&mut new.sa_mask);
                libc::sigaction(sig, &new, null_mut());
            }
        }
    }

    extern "C" fn on_signal(sig: libc::c_int) {
        // SAFETY: only async-signal-safe calls; COOKED was filled before this could run.
        unsafe {
            if UP.swap(false, Relaxed) {
                libc::write(1, RESTORE.as_ptr().cast(), RESTORE.len());
                libc::tcsetattr(0, libc::TCSANOW, (&raw const COOKED).cast());
            }
            // The default action is back, so the parent sees which signal it was.
            libc::raise(sig);
        }
    }

    #[test]
    fn a_signal_restores_what_a_normal_exit_does() {
        let mut o = vec![];
        restore(&mut o);
        assert_eq!(String::from_utf8(o).unwrap(), std::str::from_utf8(RESTORE).unwrap());
    }
}
