//! Media sessions on Windows (the system media transport controls), the
//! platform-neutral half: names and statuses as the now-playing facts use
//! them, and which players to pause when the output device goes away.

/// The playback status as MPRIS names it, from the media session's
/// `PlaybackStatus` value (`Closed` 0, `Opened` 1, `Changing` 2, `Stopped`
/// 3, `Playing` 4, `Paused` 5).
pub fn status_name(status: i32) -> &'static str {
    match status {
        4 => "Playing",
        5 => "Paused",
        3 | 0 => "Stopped",
        _ => "",
    }
}

/// A player's name from its app user model id: the executable without
/// `.exe` for desktop apps (`Spotify.exe`), the app part of a packaged
/// app (`Vendor.App_hash!App`), and the browser for the install hash
/// Firefox uses in its default location.
pub fn player_name(app_id: &str) -> String {
    let id = app_id.trim();
    // Firefox names its media sessions by a hash of its install folder;
    // this is the one for the default folder.
    if id.eq_ignore_ascii_case("308046B0AF4A39CB") {
        return "Firefox".into();
    }
    let id = id.rsplit('!').next().unwrap_or(id);
    let file = id.rsplit(['\\', '/']).next().unwrap_or(id);
    let stem = match file.len().checked_sub(4) {
        Some(cut) if file.is_char_boundary(cut) && file[cut..].eq_ignore_ascii_case(".exe") => {
            &file[..cut]
        }
        _ => file,
    };
    if stem.is_empty() {
        app_id.to_string()
    } else {
        stem.to_string()
    }
}

fn matches_name(player: &str, names: &[String]) -> bool {
    let player = player.trim();
    !player.is_empty()
        && names.iter().any(|name| {
            let name = name.trim();
            name.eq_ignore_ascii_case(player)
                || name
                    .to_lowercase()
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|word| !word.is_empty() && word.eq_ignore_ascii_case(player))
        })
}

/// Pick the strongest matching identity and require it to identify one session.
pub fn matching_session<T>(
    app_id: Option<&str>,
    package_family: Option<&str>,
    names: &[String],
    sessions: &[(String, String, T)],
) -> Option<usize> {
    if let Some(app_id) = app_id {
        let mut exact = sessions
            .iter()
            .enumerate()
            .filter(|(_, (id, _, _))| app_id.eq_ignore_ascii_case(id));
        if let Some((index, _)) = exact.next() {
            return exact.next().is_none().then_some(index);
        }
    }
    let mut candidates = sessions.iter().enumerate().filter(|(_, (id, name, _))| {
        if let Some(family) = package_family {
            id.split_once('!')
                .is_some_and(|(prefix, _)| family.eq_ignore_ascii_case(prefix))
        } else {
            app_id.is_none() && matches_name(name, names)
        }
    });
    let (index, _) = candidates.next()?;
    candidates.next().is_none().then_some(index)
}
