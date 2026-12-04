//! A film's release year from its title and the disc's running time, via Wikidata - free,
//! no account or API key. Jellyfin matches films on "Title (Year)", and disc labels never
//! carry the year.
//!
//! Titles are ambiguous ("Evolution" is a 2001 comedy and a 2021 drama), so candidates are
//! ranked by running time: a UK (PAL) DVD runs 4% fast, so a 101-minute film lasts ~97
//! minutes on disc.

use anyhow::{Result, anyhow};
use serde_json::Value;

const API: &str = "https://www.wikidata.org/w/api.php";
const USER_AGENT: &str = concat!("DISCReep/", env!("CARGO_PKG_VERSION"), " (lossless DVD/CD ripper)");
/// Wikidata classes that are films: film, feature film, animated film, 3D film, TV film,
/// documentary film.
const FILM_CLASSES: &[&str] = &["Q11424", "Q24869", "Q202866", "Q229390", "Q506240", "Q93204"];

#[derive(Debug, Clone, PartialEq)]
pub struct Film {
    pub title: String,
    pub year: Option<u32>,
    pub minutes: Option<f64>,
}

impl Film {
    /// `Evolution (2001)` - the Jellyfin folder name.
    pub fn folder_name(&self) -> String {
        match self.year {
            Some(y) => format!("{} ({y})", self.title),
            None => self.title.clone(),
        }
    }
}

fn get(agent: &ureq::Agent, params: &[(&str, &str)]) -> Result<Value> {
    let mut last = None;
    for attempt in 0..3u64 {
        let mut req = agent.get(API).header("User-Agent", USER_AGENT);
        for (k, v) in params {
            req = req.query(*k, *v);
        }
        match req.call() {
            Ok(mut r) => return Ok(serde_json::from_str(&r.body_mut().read_to_string()?)?),
            Err(e) => {
                // 429/503: Wikimedia asks clients to slow down.
                let wait = if matches!(e, ureq::Error::StatusCode(429 | 503)) { 3000 } else { 800 };
                last = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(wait * (attempt + 1)));
            }
        }
    }
    Err(anyhow!("Wikidata lookup failed: {}", last.map_or("unknown error".into(), |e| e.to_string())))
}

/// Pull films out of a `wbgetentities` response, in the order of `ids`.
pub fn parse_entities(json: &Value, ids: &[String]) -> Vec<Film> {
    ids.iter()
        .filter_map(|id| {
            let e = &json["entities"][id];
            let claims = &e["claims"];
            let values = |p: &str| claims[p].as_array().cloned().unwrap_or_default();
            let is_film = values("P31")
                .iter()
                .any(|c| c["mainsnak"]["datavalue"]["value"]["id"].as_str().is_some_and(|q| FILM_CLASSES.contains(&q)));
            if !is_film {
                return None;
            }
            // Many famous films now carry only a language-neutral ("mul") label, not an
            // English one; the English Wikipedia title is the last resort.
            let title = e["labels"]["en"]["value"]
                .as_str()
                .or(e["labels"]["mul"]["value"].as_str())
                .map(String::from)
                .or_else(|| {
                    let wiki = e["sitelinks"]["enwiki"]["title"].as_str()?;
                    // "Evolution (2001 film)" -> "Evolution"
                    Some(match wiki.rfind(" (") {
                        Some(i) if wiki.ends_with(')') => wiki[..i].to_string(),
                        _ => wiki.to_string(),
                    })
                })?;
            let year = values("P577")
                .iter()
                .filter_map(|c| c["mainsnak"]["datavalue"]["value"]["time"].as_str()?.get(1..5)?.parse::<u32>().ok())
                .min();
            let minutes = values("P2047").iter().find_map(|c| {
                let v = &c["mainsnak"]["datavalue"]["value"];
                let amount: f64 = v["amount"].as_str()?.trim_start_matches('+').parse().ok()?;
                match v["unit"].as_str()?.rsplit('/').next()? {
                    "Q7727" => Some(amount),         // minute
                    "Q11574" => Some(amount / 60.0), // second
                    "Q25235" => Some(amount * 60.0), // hour
                    _ => None,
                }
            });
            Some(Film { title, year, minutes })
        })
        .collect()
}

/// Item IDs from a `list=search` or `wbsearchentities` response.
fn ids_from(list: &Value, key: &str) -> Vec<String> {
    list.as_array().map(|a| a.iter().filter_map(|r| r[key].as_str().map(String::from)).collect()).unwrap_or_default()
}

/// Films whose title Wikidata matches to `name`, unranked.
pub fn search(name: &str) -> Result<Vec<Film>> {
    let agent: ureq::Agent =
        ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(20))).build().into();
    // Two searches, merged: the label search finds the famous film for a well-known title
    // ("The Matrix"), and a full-text search restricted to films finds lesser ones that a
    // common word ("Evolution") would bury under journals, albums and the concept itself.
    let by_label = get(
        &agent,
        &[
            ("action", "wbsearchentities"),
            ("search", name),
            ("language", "en"),
            ("uselang", "en"),
            ("type", "item"),
            ("limit", "50"),
            ("format", "json"),
        ],
    )?;
    let films_only = FILM_CLASSES.iter().map(|q| format!("P31={q}")).collect::<Vec<_>>().join("|");
    let by_text = get(
        &agent,
        &[
            ("action", "query"),
            ("list", "search"),
            ("srsearch", &format!("{name} haswbstatement:{films_only}")),
            ("srnamespace", "0"),
            ("srlimit", "25"),
            ("format", "json"),
        ],
    )?;
    let mut ids = ids_from(&by_label["search"], "id");
    for id in ids_from(&by_text["query"]["search"], "title") {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let mut films = Vec::new();
    // wbgetentities takes at most 50 IDs per call.
    for chunk in ids.chunks(50) {
        let joined = chunk.join("|");
        let entities = get(
            &agent,
            &[
                ("action", "wbgetentities"),
                ("ids", &joined),
                ("props", "labels|claims|sitelinks"),
                ("languages", "en|mul"),
                ("sitefilter", "enwiki"),
                ("format", "json"),
            ],
        )?;
        films.extend(parse_entities(&entities, chunk));
    }
    Ok(films)
}

/// Lower case, punctuation gone, and the abbreviations discs and Wikidata disagree on
/// spelled out ("Vol. 1" / "Volume 1", "Pt" / "Part").
fn normalise(s: &str) -> String {
    let s = s.replace('&', " and ");
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .map(|w| match w {
            "vol" => "volume",
            "pt" => "part",
            "ep" => "episode",
            w => w,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// How well a film's running time fits the disc's: 0 is perfect. Allows for the 4% PAL
/// speed-up. None when Wikidata has no running time.
fn runtime_fit(film_minutes: Option<f64>, disc_minutes: f64) -> Option<f64> {
    let m = film_minutes.filter(|m| *m > 0.0)?;
    let ratio = disc_minutes / m;
    Some((ratio - 1.0).abs().min((ratio - 0.96).abs()))
}

/// Best first: exact title matches before partial ones, then the closest running time.
/// `mastered` is the year the disc was made, if it says: a film released later cannot be
/// on it (this is what tells the 2001 "Evolution" from the 2021 one - both run 97 minutes).
pub fn rank(mut films: Vec<Film>, name: &str, disc_minutes: f64, mastered: Option<u32>) -> Vec<Film> {
    if let Some(m) = mastered {
        films.retain(|f| f.year.is_none_or(|y| y <= m));
    }
    let wanted = normalise(name);
    films.sort_by(|a, b| {
        let exact = |f: &Film| normalise(&f.title) != wanted;
        let fit = |f: &Film| runtime_fit(f.minutes, disc_minutes).unwrap_or(1.0);
        exact(a).cmp(&exact(b)).then(fit(a).total_cmp(&fit(b)))
    });
    films.dedup_by(|a, b| a.folder_name() == b.folder_name());
    films
}

/// The film to file under without asking: an exact title whose running time is clearly
/// the closest (within 1%, and no rival within 1%) - or the only film of that exact title.
pub fn confident(ranked: &[Film], name: &str, disc_minutes: f64) -> Option<Film> {
    let wanted = normalise(name);
    let exact: Vec<&Film> = ranked.iter().filter(|f| normalise(&f.title) == wanted && f.year.is_some()).collect();
    if exact.len() == 1 {
        return Some(exact[0].clone());
    }
    let mut fits: Vec<(f64, &Film)> =
        exact.iter().filter_map(|f| runtime_fit(f.minutes, disc_minutes).map(|d| (d, *f))).collect();
    fits.sort_by(|a, b| a.0.total_cmp(&b.0));
    match fits.as_slice() {
        [(best, film), rest @ ..] if *best <= 0.01 && rest.first().is_none_or(|(d, _)| *d > 0.01) => {
            Some((*film).clone())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn film(title: &str, year: u32, minutes: f64) -> Film {
        Film { title: title.into(), year: Some(year), minutes: Some(minutes) }
    }

    #[test]
    fn running_time_picks_between_films_of_the_same_name() {
        // The real Wikidata answer for "Evolution"; the UK disc runs 97.5 minutes.
        let found =
            vec![film("Evolution", 2021, 100.0), film("Evolution", 2001, 97.0), film("Evolution of Dance", 2010, 6.0)];
        let ranked = rank(found, "Evolution", 97.5, None);
        assert_eq!(ranked[0].folder_name(), "Evolution (2001)");
        assert_eq!(confident(&ranked, "Evolution", 97.5).unwrap().year, Some(2001));
    }

    #[test]
    fn the_mastering_date_rules_out_later_films() {
        // Wikidata gives both Evolutions 97 minutes; a disc mastered in 2002 settles it.
        let found = vec![film("Evolution", 2021, 97.0), film("Evolution", 2001, 97.0)];
        assert_eq!(confident(&rank(found.clone(), "Evolution", 97.5, None), "Evolution", 97.5), None);
        let ranked = rank(found, "Evolution", 97.5, Some(2002));
        assert_eq!(confident(&ranked, "Evolution", 97.5).unwrap().year, Some(2001));
    }

    #[test]
    fn abbreviations_match() {
        let ranked = rank(vec![film("Kill Bill: Volume 1", 2003, 110.0)], "Kill Bill: Vol. 1", 106.0, None);
        assert_eq!(confident(&ranked, "Kill Bill Vol 1", 106.0).unwrap().year, Some(2003));
    }

    #[test]
    fn pal_speedup_is_allowed_for() {
        let ranked =
            rank(vec![film("The Matrix", 1999, 136.0), film("The Matrix", 2030, 90.0)], "the matrix", 130.6, None);
        assert_eq!(confident(&ranked, "The Matrix", 130.6).unwrap().year, Some(1999));
    }

    #[test]
    fn two_plausible_films_need_a_human() {
        let ranked = rank(vec![film("Crash", 1996, 100.0), film("Crash", 2004, 112.0)], "Crash", 104.0, None);
        assert_eq!(confident(&ranked, "Crash", 104.0), None);
    }

    #[test]
    fn parses_wikidata_entities() {
        let json: Value = serde_json::from_str(
            r#"{"entities":{
              "Q1":{"labels":{"en":{"value":"Evolution"}},"claims":{
                "P31":[{"mainsnak":{"datavalue":{"value":{"id":"Q11424"}}}}],
                "P577":[{"mainsnak":{"datavalue":{"value":{"time":"+2001-06-08T00:00:00Z"}}}},
                        {"mainsnak":{"datavalue":{"value":{"time":"+2001-09-01T00:00:00Z"}}}}],
                "P2047":[{"mainsnak":{"datavalue":{"value":{"amount":"+97","unit":"http://www.wikidata.org/entity/Q7727"}}}}]}},
              "Q2":{"labels":{"en":{"value":"evolution"}},"claims":{
                "P31":[{"mainsnak":{"datavalue":{"value":{"id":"Q5"}}}}]}}}}"#,
        )
        .unwrap();
        assert_eq!(parse_entities(&json, &["Q1".into(), "Q2".into()]), vec![film("Evolution", 2001, 97.0)]);
    }
}
