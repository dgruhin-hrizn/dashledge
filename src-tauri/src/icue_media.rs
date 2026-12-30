//! What's playing on this computer, for imported iCUE widgets with the Media plugin.
//!
//! - Windows: the system's own media controls, which any player with a volume flyout uses.
//! - Mac: Spotify and Apple Music, through the same calls as Dashledge's own music pages.
//! - Linux: nothing yet, so a widget shows its empty state.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Playing {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub playing: bool,
    /// The cover as a data URL, or empty.
    pub cover: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum Action {
    PlayPause,
    Next,
    Previous,
}

/// The largest cover handed to a widget.
#[cfg_attr(target_os = "linux", allow(dead_code))]
const COVER: usize = 2 * 1024 * 1024;

/// An image as a data URL, when its first bytes say it is one.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn data_url(bytes: &[u8]) -> String {
    use base64::Engine;
    let kind = match bytes {
        [0x89, b'P', b'N', b'G', ..] => "png",
        [0xff, 0xd8, 0xff, ..] => "jpeg",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "webp",
        [b'G', b'I', b'F', b'8', ..] => "gif",
        _ => return String::new(),
    };
    if bytes.len() > COVER {
        return String::new();
    }
    format!("data:image/{kind};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

pub async fn now() -> Result<Playing, String> {
    platform::now().await
}

pub async fn control(action: Action) -> Result<(), String> {
    platform::control(action).await
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{data_url, Action, Playing, COVER};
    use serde_json::Value;
    use std::sync::Mutex;

    /// Which player last had something on, so a button goes to the one the user hears.
    static SPOTIFY: Mutex<bool> = Mutex::new(true);
    /// The last cover fetched, by its address: one song asks once.
    static LAST: Mutex<Option<(String, String)>> = Mutex::new(None);

    fn text(v: &Value, key: &str) -> String {
        v[key].as_str().unwrap_or("").chars().take(300).collect()
    }

    async fn cover(address: String) -> String {
        if address.starts_with("data:image/") {
            return if address.len() <= COVER * 4 / 3 { address } else { String::new() };
        }
        // Spotify's covers come from its own image hosts; nothing else is fetched.
        let ours = reqwest::Url::parse(&address).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some_and(|h| h.ends_with(".scdn.co") || h.ends_with(".spotifycdn.com")));
        if !ours {
            return String::new();
        }
        if let Some((_, known)) = LAST.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(a, _)| *a == address) {
            return known.clone();
        }
        let fetched = async {
            let mut reply = crate::connections::plain_client().get(&address).timeout(std::time::Duration::from_secs(8)).send().await.ok()?;
            let mut body = Vec::new();
            while let Some(piece) = reply.chunk().await.ok()? {
                body.extend_from_slice(&piece);
                if body.len() > COVER {
                    return None;
                }
            }
            Some(data_url(&body))
        }.await.unwrap_or_default();
        *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some((address, fetched.clone()));
        fetched
    }

    pub async fn now() -> Result<Playing, String> {
        let spotify = tauri::async_runtime::spawn_blocking(|| crate::instruments::spotify(0)).await.map_err(|_| "Media unavailable")?.unwrap_or(Value::Null);
        let of = |v: &Value| Playing { title: text(v, "title"), artist: text(v, "artist"), album: text(v, "album"), playing: v["playing"] == true, cover: String::new() };
        let first = of(&spotify);
        let mut chosen = (first.clone(), text_long(&spotify, "artwork"), true);
        if !first.playing {
            let music = crate::instruments::apple_music("state".into(), None, None).await.unwrap_or(Value::Null);
            let second = of(&music);
            if second.playing || first.title.is_empty() {
                chosen = (second, text_long(&music, "artwork"), false);
            }
        }
        let (mut playing, artwork, is_spotify) = chosen;
        *SPOTIFY.lock().unwrap_or_else(|e| e.into_inner()) = is_spotify;
        playing.cover = cover(artwork).await;
        Ok(playing)
    }

    fn text_long(v: &Value, key: &str) -> String {
        v[key].as_str().unwrap_or("").to_string()
    }

    pub async fn control(action: Action) -> Result<(), String> {
        let is_spotify = *SPOTIFY.lock().unwrap_or_else(|e| e.into_inner());
        if is_spotify {
            let code = match action { Action::PlayPause => 1, Action::Next => 2, Action::Previous => 3 };
            tauri::async_runtime::spawn_blocking(move || crate::instruments::spotify(code)).await.map_err(|_| "Media unavailable")??;
            return Ok(());
        }
        let name = match action {
            Action::PlayPause => {
                let state = crate::instruments::apple_music("state".into(), None, None).await?;
                if state["playing"] == true { "pause" } else { "play" }
            }
            Action::Next => "next",
            Action::Previous => "previous",
        };
        crate::instruments::apple_music(name.into(), None, None).await.map(|_| ())
    }
}

#[cfg(windows)]
mod platform {
    use super::{data_url, Action, Playing, COVER};
    use windows::core::Result as Win;
    use windows::Media::Control::{GlobalSystemMediaTransportControlsSessionManager as Manager, GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status};
    use windows::Storage::Streams::{Buffer, DataReader, InputStreamOptions};

    fn session() -> Win<Session> {
        Manager::RequestAsync()?.get()?.GetCurrentSession()
    }

    fn cover(session: &Session) -> Win<Vec<u8>> {
        let stream = session.TryGetMediaPropertiesAsync()?.get()?.Thumbnail()?.OpenReadAsync()?.get()?;
        let size = stream.Size()?.min(COVER as u64 + 1) as u32;
        let buffer = Buffer::Create(size)?;
        let filled = stream.ReadAsync(&buffer, size, InputStreamOptions::None)?.get()?;
        let reader = DataReader::FromBuffer(&filled)?;
        let mut bytes = vec![0; reader.UnconsumedBufferLength()? as usize];
        reader.ReadBytes(&mut bytes)?;
        Ok(bytes)
    }

    fn read() -> Win<Playing> {
        let session = session()?;
        let properties = session.TryGetMediaPropertiesAsync()?.get()?;
        let short = |s: Win<windows::core::HSTRING>| s.map(|s| s.to_string_lossy().chars().take(300).collect::<String>()).unwrap_or_default();
        Ok(Playing {
            title: short(properties.Title()), artist: short(properties.Artist()), album: short(properties.AlbumTitle()),
            playing: session.GetPlaybackInfo()?.PlaybackStatus()? == Status::Playing,
            cover: cover(&session).map(|b| data_url(&b)).unwrap_or_default(),
        })
    }

    pub async fn now() -> Result<Playing, String> {
        // No player open is an error to Windows and an empty answer to a widget.
        tauri::async_runtime::spawn_blocking(|| read().unwrap_or_default()).await.map_err(|_| "Media unavailable".to_string())
    }

    pub async fn control(action: Action) -> Result<(), String> {
        tauri::async_runtime::spawn_blocking(move || -> Win<bool> {
            let session = session()?;
            match action {
                Action::PlayPause => session.TryTogglePlayPauseAsync()?.get(),
                Action::Next => session.TrySkipNextAsync()?.get(),
                Action::Previous => session.TrySkipPreviousAsync()?.get(),
            }
        }).await.map_err(|_| "Media unavailable")?.map(|_| ()).map_err(|_| "Nothing is playing.".to_string())
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    use super::{Action, Playing};
    pub async fn now() -> Result<Playing, String> {
        Ok(Playing::default())
    }
    pub async fn control(_action: Action) -> Result<(), String> {
        Err("Media controls aren’t available on this system yet.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_real_image_becomes_a_cover() {
        assert!(data_url(b"\x89PNG\r\n\x1a\n...").starts_with("data:image/png;base64,"));
        assert_eq!(data_url(b"<svg onload=x>"), "");
        assert_eq!(data_url(&[&[0xff, 0xd8, 0xff][..], &vec![0; COVER]].concat()), "", "too large");
    }
}
