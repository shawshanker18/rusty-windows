//! Virtual desktops for shell mode. Windows' own virtual desktops live inside Explorer (twinui), so
//! without Explorer there are none; these are ours: each desktop keeps a set of windows, and switching
//! hides the windows of the desktop you leave and shows those of the one you go to. New windows open on
//! the desktop you are on. Win+Ctrl+D adds one, Win+Ctrl+Left/Right switch, Win+Ctrl+F4 closes the current
//! one (its windows move to the neighbour); Task View's strip lists them, with "New desktop".
//!
//! Crash safety: the windows hidden on other desktops are written to a file at every change; a shell that
//! starts (or restarts after a crash) shows them all again, so no window is ever lost behind a desktop.

use std::sync::Mutex;

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::*;

pub struct Desks {
    pub names: Vec<String>,
    pub cur: usize,
    /// windows kept on desktops other than the current one: (window, desktop)
    pub away: Vec<(isize, usize)>,
}

pub static DESKS: Mutex<Desks> = Mutex::new(Desks { names: Vec::new(), cur: 0, away: Vec::new() });

/// What a switch does: the windows to hide (the ones on screen now, which stay with `from`), the ones to
/// show (kept on `to`), and the new list of windows kept away.
pub fn plan_switch(away: &[(isize, usize)], on_screen: &[isize], from: usize, to: usize) -> (Vec<isize>, Vec<isize>, Vec<(isize, usize)>) {
    let show: Vec<isize> = away.iter().filter(|w| w.1 == to).map(|w| w.0).collect();
    let mut kept: Vec<(isize, usize)> = away.iter().filter(|w| w.1 != to).copied().collect();
    let hide: Vec<isize> = on_screen.iter().filter(|h| !show.contains(h)).copied().collect();
    kept.extend(hide.iter().map(|h| (*h, from)));
    (hide, show, kept)
}

/// Closing desktop `k` (of `n`): which desktop its windows go to (the one before it, or the next for the
/// first), and the list of windows kept away after the desktops after it move down one.
pub fn plan_close(away: &[(isize, usize)], k: usize, n: usize) -> (usize, Vec<(isize, usize)>) {
    let to = if k > 0 { k - 1 } else { 1.min(n - 1) };
    let kept = away.iter().map(|&(h, d)| {
        let d = if d == k { to } else { d };
        (h, if d > k { d - 1 } else { d })
    }).collect();
    (if to > k { to - 1 } else { to }, kept)
}

fn state_path() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join(format!("vdesk-hidden{}.txt", crate::session::desk_suffix()))
}

fn save(d: &Desks) {
    let text: String = d.away.iter().map(|(h, k)| format!("{h} {k}\r\n")).collect();
    let _ = std::fs::create_dir_all(state_path().parent().unwrap());
    let _ = std::fs::write(state_path(), text);
}

/// At shell start: any window left hidden by a previous run comes back, on desktop 1.
pub unsafe fn restore_after_restart() {
    for line in std::fs::read_to_string(state_path()).unwrap_or_default().lines() {
        if let Some(h) = line.split(' ').next().and_then(|h| h.parse::<isize>().ok()) {
            let h = HWND(h as *mut _);
            if IsWindow(Some(h)).as_bool() {
                let _ = ShowWindowAsync(h, SW_SHOWNA);
            }
        }
    }
    let _ = std::fs::remove_file(state_path());
    let mut d = DESKS.lock().unwrap();
    *d = Desks { names: vec!["Desktop 1".into()], cur: 0, away: Vec::new() };
}

fn ensure(d: &mut Desks) {
    if d.names.is_empty() {
        d.names.push("Desktop 1".into());
    }
}

/// The windows on screen now that belong to a desktop (Alt+Tab's list: app windows, minimised ones too).
unsafe fn on_screen() -> Vec<isize> {
    crate::alttab::windows().into_iter().map(|h| h.0 as isize).collect()
}

/// Go to desktop `to`.
pub unsafe fn switch(to: usize) {
    let (hide, show) = {
        let mut d = DESKS.lock().unwrap();
        ensure(&mut d);
        if to >= d.names.len() || to == d.cur {
            return;
        }
        let (hide, show, kept) = plan_switch(&d.away, &on_screen(), d.cur, to);
        d.away = kept;
        d.cur = to;
        save(&d);
        (hide, show)
    };
    // async: a hung app must not stall the shell
    for h in &hide {
        let _ = ShowWindowAsync(HWND(*h as *mut _), SW_HIDE);
    }
    for h in show.iter().rev() {
        let _ = ShowWindowAsync(HWND(*h as *mut _), SW_SHOWNA);
    }
    // the front window of that desktop gets the focus, or the desktop itself
    match show.first() {
        Some(h) => crate::flyout::force_foreground(HWND(*h as *mut _)),
        None => {
            if let Ok(d) = FindWindowW(windows::core::w!("shellbits_desktop"), None) {
                crate::flyout::force_foreground(d);
            }
        }
    }
    crate::taskbar::refresh_soon();
}

/// Win+Ctrl+Left / Right.
pub unsafe fn step(right: bool) {
    let (cur, n) = { let mut d = DESKS.lock().unwrap(); ensure(&mut d); (d.cur, d.names.len()) };
    let to = if right { cur + 1 } else { cur.wrapping_sub(1) };
    if to < n {
        switch(to);
    }
}

/// Win+Ctrl+D / "New desktop": add one and go there.
pub unsafe fn add() {
    let n = {
        let mut d = DESKS.lock().unwrap();
        ensure(&mut d);
        // the next unused "Desktop N", as Windows names them
        let mut k = d.names.len() + 1;
        while d.names.iter().any(|x| *x == format!("Desktop {k}")) {
            k += 1;
        }
        d.names.push(format!("Desktop {k}"));
        d.names.len() - 1
    };
    switch(n);
}

/// Win+Ctrl+F4 / the X on a desktop: close desktop `k`; its windows join the neighbour.
pub unsafe fn close(k: usize) {
    let show = {
        let mut d = DESKS.lock().unwrap();
        ensure(&mut d);
        let n = d.names.len();
        if n < 2 || k >= n {
            return;
        }
        let (to, kept) = plan_close(&d.away, k, n);
        let was_cur = d.cur == k;
        d.names.remove(k);
        d.away = kept;
        // closing the one you are on: you land on the neighbour, with its windows and the closed one's
        if was_cur {
            d.cur = to;
        } else if d.cur > k {
            d.cur -= 1;
        }
        let cur = d.cur;
        let show: Vec<isize> = d.away.iter().filter(|w| w.1 == cur).map(|w| w.0).collect();
        d.away.retain(|w| w.1 != cur);
        save(&d);
        show
    };
    for h in show {
        let _ = ShowWindowAsync(HWND(h as *mut _), SW_SHOWNA);
    }
    crate::taskbar::refresh_soon();
}

/// Task View's "Move to": window `h` goes to desktop `k` (None = a new one), out of sight if that is not
/// the desktop you are on.
pub unsafe fn move_window(h: isize, k: Option<usize>) {
    {
        let mut d = DESKS.lock().unwrap();
        ensure(&mut d);
        let k = match k {
            Some(k) if k < d.names.len() => k,
            Some(_) => return,
            None => {
                let mut n = d.names.len() + 1;
                while d.names.iter().any(|x| *x == format!("Desktop {n}")) {
                    n += 1;
                }
                d.names.push(format!("Desktop {n}"));
                d.names.len() - 1
            }
        };
        if k == d.cur {
            return;
        }
        d.away.retain(|w| w.0 != h);
        d.away.push((h, k));
        save(&d);
    }
    let _ = ShowWindowAsync(HWND(h as *mut _), SW_HIDE);
    crate::taskbar::refresh_soon();
}

/// Rename desktop `k`.
pub fn rename(k: usize, name: &str) {
    let mut d = DESKS.lock().unwrap();
    if let Some(n) = d.names.get_mut(k) {
        let name = name.trim();
        if !name.is_empty() {
            *n = name.chars().take(40).collect();
        }
    }
}

/// For Task View's strip: the names and which one is current.
pub fn list() -> (Vec<String>, usize) {
    let mut d = DESKS.lock().unwrap();
    ensure(&mut d);
    (d.names.clone(), d.cur)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn switching_hides_these_and_shows_those() {
        // desktop 1 kept window 9 away; on screen now (desktop 0): 1 and 2
        let (hide, show, kept) = plan_switch(&[(9, 1)], &[1, 2], 0, 1);
        assert_eq!(hide, vec![1, 2]);
        assert_eq!(show, vec![9]);
        assert_eq!(kept, vec![(1, 0), (2, 0)]);
        // and back again
        let (hide, show, kept) = plan_switch(&kept, &[9], 1, 0);
        assert_eq!((hide, show), (vec![9], vec![1, 2]));
        assert_eq!(kept, vec![(9, 1)]);
    }
    #[test]
    fn closing_moves_windows_to_the_neighbour() {
        // three desktops; window 5 on desktop 2, 6 on desktop 1; close desktop 1 -> 6 goes to 0, 5 becomes desktop 1
        let (to, kept) = plan_close(&[(5, 2), (6, 1)], 1, 3);
        assert_eq!(to, 0);
        assert_eq!(kept, vec![(5, 1), (6, 0)]);
        // closing the first: its windows go to the next one, which becomes the first
        let (to, kept) = plan_close(&[(7, 0), (8, 1)], 0, 2);
        assert_eq!(to, 0);
        assert_eq!(kept, vec![(7, 0), (8, 0)]);
    }
}
