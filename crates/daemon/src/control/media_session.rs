//! Media sessions on Windows (the system media transport controls), the
//! platform-neutral half: names and statuses as the now-playing facts use
//! them, and which players to pause when the output device goes away.

#![cfg_attr(not(windows), allow(dead_code))]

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

#[cfg(test)]
mod tests {
    use super::*;

    fn session(app: &str) -> (String, String, ()) {
        (app.into(), player_name(app), ())
    }

    #[test]
    fn player_names_come_from_app_ids() {
        assert_eq!(player_name("Spotify.exe"), "Spotify");
        assert_eq!(player_name("Chrome"), "Chrome");
        assert_eq!(
            player_name("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"),
            "Microsoft.ZuneMusic"
        );
        assert_eq!(player_name(r"C:\Tools\foobar2000.exe"), "foobar2000");
        assert_eq!(player_name("308046B0AF4A39CB"), "Firefox");
        assert_eq!(player_name(".exe"), ".exe");
    }

    #[test]
    fn statuses_map_to_mpris_names() {
        assert_eq!(status_name(4), "Playing");
        assert_eq!(status_name(5), "Paused");
        assert_eq!(status_name(3), "Stopped");
        assert_eq!(status_name(2), "");
    }

    #[test]
    fn pause_matching_prefers_the_full_app_id_and_falls_back_to_package_family() {
        let family = Some("Vendor.Player_hash");
        let playback = session("vendor.player_hash!Playback");
        let other = session("Other.Player_hash!Playback");
        let control = session("Vendor.Player_hash!Control");
        assert_eq!(
            matching_session(
                Some("Vendor.Player_hash!Process"),
                family,
                &[],
                &[other.clone(), playback.clone()]
            ),
            Some(1)
        );
        assert_eq!(
            matching_session(None, family, &[], &[other, playback.clone()]),
            Some(1)
        );
        assert_eq!(
            matching_session(None, family, &[], &[playback.clone(), control.clone()]),
            None
        );
        assert_eq!(
            matching_session(Some(&control.0), family, &[], &[playback, control.clone()]),
            Some(1)
        );
        assert_eq!(
            matching_session(
                Some(&control.0),
                family,
                &[],
                &[control.clone(), control.clone()]
            ),
            None
        );
    }

    #[test]
    fn pause_matching_keeps_unambiguous_desktop_name_matches() {
        let chrome = session("Chrome");
        let spotify = session("Spotify.exe");
        let names = ["Google Chrome".into()];
        assert_eq!(
            matching_session(None, None, &names, &[spotify.clone(), chrome.clone()]),
            Some(1)
        );
        assert_eq!(
            matching_session(None, None, &names, &[chrome.clone(), chrome]),
            None
        );
        assert_eq!(matching_session(None, None, &names, &[spotify]), None);
        assert_eq!(
            matching_session(
                None,
                None,
                &["Spotify.exe".into()],
                &[session("Spotify.exe")]
            ),
            Some(0)
        );
        assert_eq!(matching_session::<()>(None, None, &names, &[]), None);
    }
}
