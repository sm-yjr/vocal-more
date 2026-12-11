// SPDX-License-Identifier: GPL-3.0-only
//! Product version from pyproject.toml: `[project].version` (PEP 440, `X.Y.Z`
//! or `X.Y.ZbN`) plus `[tool.vocal-more].build` (`"yy.mmdd.buildno"`, or a
//! legacy positive integer), shown as `X.Y.Z Build yy.mmdd.buildno` /
//! `X.Y.Z-beta.N Build yy.mmdd.buildno` (or legacy `X.Y.Z+B`) — the same text
//! packaging writes to `VocalMoreVersion`.

enum BuildId<'a> {
    Date(&'a str),
    Legacy(u32),
}

fn strip_comment(raw: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in raw.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return raw[..idx].trim(),
            _ => {}
        }
    }
    raw.trim()
}

fn is_valid_date_build(value: &str) -> bool {
    let mut parts = value.split('.');
    let (Some(yy), Some(mmdd), Some(buildno), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if yy.len() != 2 || mmdd.len() != 4 || !digits(yy) || !digits(mmdd) || !digits(buildno) {
        return false;
    }
    if buildno.starts_with('0') {
        return false;
    }
    let year = 2000u32 + yy.parse::<u32>().unwrap_or(0);
    let month = mmdd[..2].parse::<u32>().unwrap_or(0);
    let day = mmdd[2..].parse::<u32>().unwrap_or(0);
    let is_leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=max_day).contains(&day)
}

fn parse_build(raw: &str) -> Option<BuildId<'_>> {
    let cleaned = strip_comment(raw);
    if let Some(quoted) = cleaned.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        is_valid_date_build(quoted).then_some(BuildId::Date(quoted))
    } else {
        cleaned
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0)
            .map(BuildId::Legacy)
    }
}

fn main() {
    let manifest = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let project = manifest.join("../../../pyproject.toml");
    println!("cargo:rerun-if-changed={}", project.display());
    let source =
        std::fs::read_to_string(project).expect("read product version from pyproject.toml");
    let mut section = "";
    let mut version = None;
    let mut build = None;
    for line in source.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match (section, key.trim()) {
            ("[project]", "version") => {
                version = strip_comment(value)
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'));
            }
            ("[tool.vocal-more]", "build") => build = parse_build(value),
            _ => {}
        }
    }
    let version = version.expect("[project].version must be an explicit quoted version");
    let build = build.expect(
        "[tool.vocal-more].build must be \"yy.mmdd.buildno\" (or a legacy positive integer)",
    );
    let (base, beta) = match version.split_once('b') {
        Some((base, number)) => (base, Some(number)),
        None => (version, None),
    };
    let numeric = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    assert!(
        base.split('.').count() == 3 && base.split('.').all(numeric) && beta.is_none_or(numeric),
        "[project].version must be X.Y.Z or X.Y.ZbN (alpha releases are retired)"
    );
    let semver = match beta {
        Some(number) => format!("{base}-beta.{number}"),
        None => base.to_string(),
    };
    let display = match build {
        BuildId::Date(id) => format!("{semver} Build {id}"),
        BuildId::Legacy(number) => format!("{semver}+{number}"),
    };
    println!("cargo:rustc-env=VOCAL_MORE_PRODUCT_VERSION={display}");
}
