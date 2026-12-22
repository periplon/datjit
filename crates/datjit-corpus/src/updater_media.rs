//! Artists and film people from MusicBrainz and IMDb.

use std::io::BufReader;

use datjit_core::error::DatjitError;
use serde_json::{json, Value as Json};

use crate::fetch::{corpus_error, lines, Fetcher, Header};
use crate::updater::{without_empty, Source};

const MAX_ARTISTS: usize = 20_000;
const MAX_PEOPLE: usize = 20_000;

pub(crate) const SOURCES: &[Source] = &[
    Source {
        name: "MusicBrainz Artists",
        description: "Artist names from MusicBrainz open music database",
        url: "https://data.metabrainz.org/pub/musicbrainz/data/fullexport/",
        license: "CC0",
        category: "media",
        file: "shared/musicbrainz_artists.json",
        min_rows: MAX_ARTISTS,
        build: musicbrainz_artists,
    },
    Source {
        name: "IMDb Names",
        description: "Actor and crew names from IMDb non-commercial datasets",
        url: "https://datasets.imdbws.com/name.basics.tsv.gz",
        license: "Non-commercial",
        category: "media",
        file: "shared/imdb_names.json",
        min_rows: MAX_PEOPLE,
        build: imdb_names,
    },
];

fn has_latin_name(name: &str) -> bool {
    name.len() >= 2 && name.chars().any(|c| c.is_ascii_alphabetic())
}

/// Reads the `artist` table of the newest dump, in PostgreSQL COPY format. Columns: id, gid,
/// name, sort_name, six date parts, type, ...
fn musicbrainz_artists(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let latest = fetch.text(&format!("{url}LATEST"))?;
    let latest = latest.trim();
    if latest.is_empty() || !latest.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        return Err(corpus_error("MusicBrainz names no latest dump"));
    }
    let tar_error = |e: std::io::Error| corpus_error(format!("read MusicBrainz dump: {e}"));
    let mut archive = tar::Archive::new(fetch.bunzip2(&format!("{url}{latest}/mbdump.tar.bz2"))?);
    for entry in archive.entries().map_err(tar_error)? {
        let entry = entry.map_err(tar_error)?;
        if !entry.path().map_err(tar_error)?.ends_with("mbdump/artist") {
            continue;
        }
        let mut rows = Vec::new();
        for line in lines(BufReader::new(entry)) {
            let line = line?;
            let columns: Vec<&str> = line.split('\t').collect();
            // `\N` stands for a missing value.
            if columns.len() < 4 || columns[2] == "\\N" || !has_latin_name(columns[2].trim()) {
                continue;
            }
            let artist_type = match columns.get(10).map_or("", |t| t.trim()) {
                "1" => "Person",
                "2" => "Group",
                "3" => "Orchestra",
                "4" => "Choir",
                "5" => "Character",
                "6" => "Other",
                _ => "",
            };
            rows.push(without_empty(json!({
                "name": columns[2].trim(),
                "sort_name": columns[3].trim(),
                "artist_type": artist_type,
            })));
            if rows.len() == MAX_ARTISTS {
                break;
            }
        }
        return Ok(rows.into());
    }
    Err(corpus_error("MusicBrainz dump has no artist table"))
}

fn imdb_names(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let mut lines = lines(fetch.gunzip(url)?);
    let header = lines
        .next()
        .ok_or_else(|| corpus_error("download is empty"))??;
    let header = Header::from_tsv(&header);
    let name = header.need("primaryname")?;
    let (birth, professions) = (
        Some(header.need("birthyear")?),
        Some(header.need("primaryprofession")?),
    );

    let mut rows = Vec::new();
    for line in lines {
        let line = line?;
        let columns: Vec<&str> = line.split('\t').collect();
        // `\N` stands for a missing value.
        let column = |i: Option<usize>| {
            let text = i.and_then(|i| columns.get(i)).map_or("", |c| c.trim());
            if text == "\\N" {
                ""
            } else {
                text
            }
        };
        if column(Some(name)).len() < 2 {
            continue;
        }
        rows.push(without_empty(json!({
            "name": column(Some(name)),
            "birth_year": column(birth).parse::<u16>().ok(),
            "professions": column(professions),
        })));
        if rows.len() == MAX_PEOPLE {
            break;
        }
    }
    Ok(rows.into())
}
