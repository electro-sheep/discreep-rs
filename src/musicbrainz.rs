//! Album, artist and track names for an audio CD from MusicBrainz - the database Jellyfin
//! itself uses for music. Only the disc's track layout (its disc ID and offsets) is sent.

use anyhow::{Result, anyhow};
use serde_json::Value;

use crate::cd::Toc;

const API: &str = "https://musicbrainz.org/ws/2";
/// MusicBrainz asks every client to identify itself.
const USER_AGENT: &str = concat!("DISCReep/", env!("CARGO_PKG_VERSION"), " (lossless DVD/CD ripper)");

#[derive(Debug, Clone, PartialEq)]
pub struct TrackMeta {
    pub title: String,
    pub artist: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    /// MusicBrainz release ID - also fetches the cover art.
    pub id: String,
    pub artist: String,
    pub album: String,
    pub year: Option<String>,
    /// Which disc of how many (box sets, double albums).
    pub disc: u32,
    pub discs: u32,
    pub tracks: Vec<TrackMeta>,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(20))).build().into()
}

fn credit(v: &Value) -> Option<String> {
    let parts = v.as_array()?;
    let s: String = parts
        .iter()
        .map(|c| {
            let name = c["name"].as_str().unwrap_or_default();
            format!("{name}{}", c["joinphrase"].as_str().unwrap_or_default())
        })
        .collect();
    (!s.trim().is_empty()).then(|| s.trim().to_string())
}

/// Pick the release and medium for this disc from a `/discid` response. Prefers a medium
/// that lists this exact disc ID, then one with the right number of tracks; among
/// releases, official ones first, in the order MusicBrainz gave.
pub fn parse_release(json: &Value, disc_id: &str, track_count: usize) -> Option<Release> {
    let releases = json["releases"].as_array()?;
    let mut ranked: Vec<&Value> = releases.iter().collect();
    ranked.sort_by_key(|r| r["status"].as_str() != Some("Official"));
    let has_id = |m: &Value| m["discs"].as_array().is_some_and(|d| d.iter().any(|x| x["id"] == disc_id));
    let fits = |m: &Value| m["tracks"].as_array().is_some_and(|t| t.len() == track_count);
    let (release, medium) = ranked
        .iter()
        .find_map(|r| r["media"].as_array()?.iter().find(|m| has_id(m) && fits(m)).map(|m| (*r, m)))
        .or_else(|| ranked.iter().find_map(|r| r["media"].as_array()?.iter().find(|m| fits(m)).map(|m| (*r, m))))?;

    let artist = credit(&release["artist-credit"]).unwrap_or_else(|| "Unknown Artist".into());
    let tracks = medium["tracks"]
        .as_array()?
        .iter()
        .map(|t| {
            let title = t["title"].as_str().or(t["recording"]["title"].as_str()).unwrap_or("Untitled");
            let by = credit(&t["artist-credit"]).or_else(|| credit(&t["recording"]["artist-credit"]));
            TrackMeta { title: title.to_string(), artist: by.unwrap_or_else(|| artist.clone()) }
        })
        .collect();
    Some(Release {
        id: release["id"].as_str()?.to_string(),
        artist,
        album: release["title"].as_str().unwrap_or("Unknown Album").to_string(),
        year: release["date"].as_str().filter(|d| d.len() >= 4).map(|d| d[..4].to_string()),
        disc: medium["position"].as_u64().unwrap_or(1) as u32,
        discs: release["media"].as_array().map_or(1, |m| m.len() as u32),
        tracks,
    })
}

/// Look the disc up. `Ok(None)` when MusicBrainz doesn't know it; `Err` when it couldn't
/// be asked (offline, timeout).
pub fn lookup(toc: &Toc) -> Result<Option<Release>> {
    let id = toc.musicbrainz_id();
    // `toc=` makes an unknown ID fall back to a fuzzy match on the track layout.
    let url =
        format!("{API}/discid/{id}?toc={}&inc=artist-credits+recordings&cdstubs=no&fmt=json", toc.musicbrainz_toc());
    // MusicBrainz answers 503 when its servers are busy (a global limit, not ours) and
    // asks for a retry a second later.
    let mut attempt = 0;
    let mut response = loop {
        attempt += 1;
        match agent().get(&url).header("User-Agent", USER_AGENT).call() {
            Ok(r) => break r,
            Err(ureq::Error::StatusCode(404)) => return Ok(None),
            Err(ureq::Error::StatusCode(503)) if attempt < 6 => {
                std::thread::sleep(std::time::Duration::from_millis(1500 * attempt));
            }
            Err(e) => return Err(anyhow!("MusicBrainz lookup failed: {e}")),
        }
    };
    let json: Value = serde_json::from_str(&response.body_mut().read_to_string()?)?;
    Ok(parse_release(&json, &id, toc.audio_tracks().len()))
}

/// The front cover, if the Cover Art Archive has one.
pub fn cover_art(release_id: &str) -> Option<Vec<u8>> {
    let url = format!("https://coverartarchive.org/release/{release_id}/front-500");
    let mut response = agent().get(&url).header("User-Agent", USER_AGENT).call().ok()?;
    response.body_mut().with_config().limit(20 * 1024 * 1024).read_to_vec().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_medium_with_this_disc_id() {
        let json: Value = serde_json::from_str(
            r#"{"releases":[
              {"id":"r-bootleg","status":"Bootleg","title":"1","date":"2000","artist-credit":[{"name":"The Beatles","joinphrase":""}],
               "media":[{"position":1,"discs":[{"id":"ABC"}],"tracks":[{"title":"x"},{"title":"y"}]}]},
              {"id":"r1","status":"Official","title":"1","date":"2000-11-13",
               "artist-credit":[{"name":"The Beatles","joinphrase":""}],
               "media":[{"position":1,"discs":[{"id":"ABC"}],"tracks":[
                 {"title":"Love Me Do"},
                 {"title":"From Me to You","artist-credit":[{"name":"The Beatles","joinphrase":""}]}]}]}
            ]}"#,
        )
        .unwrap();
        let r = parse_release(&json, "ABC", 2).unwrap();
        assert_eq!(r.id, "r1");
        assert_eq!((r.artist.as_str(), r.album.as_str(), r.year.as_deref()), ("The Beatles", "1", Some("2000")));
        assert_eq!(r.tracks[0], TrackMeta { title: "Love Me Do".into(), artist: "The Beatles".into() });
        assert_eq!((r.disc, r.discs), (1, 1));
    }

    #[test]
    fn joins_multi_artist_credits() {
        let v: Value =
            serde_json::from_str(r#"[{"name":"Simon","joinphrase":" & "},{"name":"Garfunkel","joinphrase":""}]"#)
                .unwrap();
        assert_eq!(credit(&v).as_deref(), Some("Simon & Garfunkel"));
    }

    #[test]
    fn wrong_track_count_is_no_match() {
        let json: Value =
            serde_json::from_str(r#"{"releases":[{"id":"r","title":"t","media":[{"tracks":[{"title":"a"}]}]}]}"#)
                .unwrap();
        assert!(parse_release(&json, "X", 5).is_none());
    }
}
