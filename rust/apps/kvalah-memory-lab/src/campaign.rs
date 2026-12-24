//! Frozen MT01.3 placement and per-connection read order.
use crate::{
    bad, check, hash, parse_id,
    short_pages::{Plan, Role, Selection},
    ui_qualification,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::VecDeque, io};

pub const ROWS: usize = 128;
pub const CATALOG_FILE: &str = "mt013-pages.json";
const CATALOG_PIN: &str = "75d416f7e1741ee10c42dcca92fc0d55057a50df71cfe0c1357d954e3ae19285";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "u16", into = "u16")]
pub enum Cache {
    Cold,
    Verified,
}

impl TryFrom<u16> for Cache {
    type Error = io::Error;

    fn try_from(raw: u16) -> io::Result<Self> {
        match raw {
            0 => Ok(Self::Cold),
            512 => Ok(Self::Verified),
            _ => Err(bad()),
        }
    }
}

impl From<Cache> for u16 {
    fn from(cache: Cache) -> Self {
        match cache {
            Cache::Cold => 0,
            Cache::Verified => 512,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    pages: Vec<PageIdentity>,
    schema: u8,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageIdentity {
    pub(crate) positions: usize,
    pub(crate) row: String,
    pub(crate) sha256: String,
    pub(crate) source_index: usize,
}

pub(crate) fn catalog(raw: &[u8]) -> io::Result<Vec<PageIdentity>> {
    catalog_for(Selection::ScoreFour, raw)
}

pub(crate) fn catalog_for(selection: Selection, raw: &[u8]) -> io::Result<Vec<PageIdentity>> {
    let pin = match selection {
        Selection::ScoreFour => CATALOG_PIN,
        Selection::ScoreUiQualificationV1 => ui_qualification::SCOPED_CATALOG,
        _ => return Err(bad()),
    };
    let indices = selection.indices();
    check(hash(raw) == parse_id(pin)?)?;
    let catalog: Catalog = serde_json::from_slice(raw)?;
    check(catalog.schema == 1 && catalog.pages.len() == indices.len())?;
    for (&source_index, page) in indices.iter().zip(&catalog.pages) {
        check(page.source_index == source_index && (1..=192).contains(&page.positions))?;
        parse_id(&page.row)?;
        parse_id(&page.sha256)?;
    }
    Ok(catalog.pages)
}

pub(crate) fn proof_catalog(
    selection: Selection,
    pages: &[Value],
) -> io::Result<Vec<PageIdentity>> {
    check(pages.len() == selection.indices().len())?;
    let pages = pages
        .iter()
        .zip(selection.indices())
        .enumerate()
        .map(|(i, (page, &source_index))| {
            check(page["i"] == i && page["source_index"] == source_index)?;
            Ok(PageIdentity {
                positions: page["positions"].as_array().ok_or_else(bad)?.len(),
                row: page["row"].as_str().ok_or_else(bad)?.to_owned(),
                sha256: page["row_digest"].as_str().ok_or_else(bad)?.to_owned(),
                source_index,
            })
        })
        .collect::<io::Result<_>>()?;
    verify_catalog_identities(selection, pages)
}

pub(crate) fn verify_catalog_identities(
    selection: Selection,
    pages: Vec<PageIdentity>,
) -> io::Result<Vec<PageIdentity>> {
    let mut encoded = serde_json::to_vec(&Catalog { pages, schema: 1 })?;
    encoded.push(b'\n');
    catalog_for(selection, &encoded)
}

fn frozen_reads(role: Role, cache: Cache) -> io::Result<(usize, &'static str)> {
    // Computed offline from the frozen ordered rows, bank and rendezvous placement.
    // A provider accepts only its own ordered miss sequence, never a caller's subset.
    Ok(match (role, cache) {
        (Role::Rog, Cache::Cold) => (
            445,
            "2fc0e4786eb633ce76d29fd59179edbb5de9063c5de2c646886d33c468e8fe33",
        ),
        (Role::Mac, Cache::Cold) => (
            412,
            "e270f88aa7dfd180081c46cdff7e785f810c263aeb2c8b8f7f8f8b770306e7c8",
        ),
        (Role::S21, Cache::Cold) => (
            449,
            "532cab5b4eba5b5070eb89a8adf28493a18875c2c676d718d9335c44bf064684",
        ),
        (Role::Rog, Cache::Verified) => (
            125,
            "4f25504a3a948a01167ae33f7b485698c7ac95353cc38508cccd404ef14d9539",
        ),
        (Role::Mac, Cache::Verified) => (
            145,
            "5ef29bb80a60894d68ce3ff6ee7b1efaa03a517cb8d6211b65da13076413c63b",
        ),
        (Role::S21, Cache::Verified) => (
            114,
            "219da9404ef74a32ed51240a5a183e8191e0ad598d0c04b2cbf7208716d640a4",
        ),
        (Role::Msi, _) => return Err(bad()),
    })
}

pub(crate) fn check_reads(role: Role, cache: Cache, reads: &[String]) -> io::Result<()> {
    let (count, pin) = frozen_reads(role, cache)?;
    check(reads.len() == count && hash(&serde_json::to_vec(reads)?) == parse_id(pin)?)
}

pub(crate) const S21_CACHE_QUALIFICATION_READS: u32 = 12;

pub(crate) fn check_qualification_reads(role: Role, reads: &[String]) -> io::Result<()> {
    // Ordered first uses independently derived from the frozen pages 1, 2 and 3.
    let (count, pin) = match role {
        Role::Rog => (
            13,
            "eb75c3ffc5b216d3cd6bc34bfa59a2cb4936aa746d40f22677037c6685873da4",
        ),
        Role::Mac => (
            15,
            "dda8596159de89b56da64d848205f667772c36aa33929414e417fc4d74edc0c6",
        ),
        Role::S21 => (
            S21_CACHE_QUALIFICATION_READS as usize,
            "ab3b69f986c3f9fec8db392684325c8aa8afaed80a40979db4cc6b3ef2884821",
        ),
        Role::Msi => return Err(bad()),
    };
    check(reads.len() == count && hash(&serde_json::to_vec(reads)?) == parse_id(pin)?)
}

#[derive(Debug, PartialEq, Eq)]
pub struct ReadUse {
    /// The original signed G sequence within this connection.
    pub sequence: usize,
    pub cache_hit: bool,
}

pub struct ReadSchedule {
    pub fetch: Vec<String>,
    /// One reference per distinct object within each row, in first-use order.
    pub uses: Vec<Vec<ReadUse>>,
}

/// Apply the same read order and cache rules during planning and evidence replay.
pub(crate) fn schedule_rows<'a>(
    rows: impl IntoIterator<Item = Vec<&'a str>>,
    capacity: Cache,
) -> ReadSchedule {
    let mut fetch = Vec::new();
    let mut uses = Vec::new();
    let mut lru = VecDeque::<(&str, usize)>::new();
    let capacity = usize::from(u16::from(capacity));
    for row in rows {
        let mut current = Vec::new();
        for id in row {
            let result = if let Some(position) = lru.iter().position(|&(cached, _)| cached == id) {
                let entry = lru.remove(position).expect("position from this queue");
                lru.push_back(entry);
                ReadUse {
                    sequence: entry.1,
                    cache_hit: true,
                }
            } else {
                let sequence = fetch.len();
                fetch.push(id.to_owned());
                if capacity != 0 {
                    if lru.len() == capacity {
                        lru.pop_front();
                    }
                    lru.push_back((id, sequence));
                }
                ReadUse {
                    sequence,
                    cache_hit: false,
                }
            };
            current.push(result);
        }
        uses.push(current);
    }
    ReadSchedule { fetch, uses }
}

pub fn schedule(plan: &Plan, role: Role, cache: Cache) -> io::Result<ReadSchedule> {
    check(plan.selection.cache(u32::from(u16::from(cache)))? == Some(cache))?;
    check(
        plan.pages.iter().map(|page| page.source_index).eq(plan
            .selection
            .indices()
            .iter()
            .copied()),
    )?;
    let result = schedule_rows(
        plan.pages.iter().map(|page| page.ordered_reads(role)),
        cache,
    );
    match plan.selection {
        Selection::ScoreFour => check_reads(role, cache, &result.fetch)?,
        Selection::ScoreShortCacheV1 => check_qualification_reads(role, &result.fetch)?,
        Selection::ScoreUiQualificationV1 => {
            ui_qualification::verify_read_order(role, &result.fetch)?
        }
        _ => return Err(bad()),
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CampaignReads, ReadGrant, short_pages::Selection};

    #[test]
    #[ignore = "private frozen rows and short qualification input"]
    fn qualification_uses_the_original_peer_reads_in_frozen_page_order() -> io::Result<()> {
        let root = std::path::PathBuf::from(std::env::var_os("MT013_FIXTURE_DIR").ok_or_else(bad)?);
        let qualified_input = std::env::var_os("MT013_QUALIFICATION_ROWS").ok_or_else(bad)?;
        let frozen = std::fs::read(root.join("rows.json"))?;
        let bank = std::fs::read(root.join("bank.json"))?;
        let selected = std::fs::read(qualified_input)?;
        let mode = Selection::parse("score-short-cache-v1", 3)?;
        let plan = mode.authorize(&frozen, &selected, &bank, None)?;
        assert_eq!(
            plan.pages.iter().map(|p| p.positions.len()).sum::<usize>(),
            121
        );
        for (role, expected_misses, expected_hits) in [
            (Role::Rog, 13, vec![(3, 2)]),
            (Role::Mac, 15, vec![]),
            (Role::S21, 12, vec![(2, 9), (3, 1), (3, 9)]),
        ] {
            let warm = schedule(&plan, role, Cache::Verified)?;
            assert_eq!(warm.fetch.len(), expected_misses);
            let hits = warm
                .uses
                .iter()
                .enumerate()
                .flat_map(|(row, uses)| {
                    uses.iter()
                        .filter(|read| read.cache_hit)
                        .map(move |read| (row + 1, read.sequence))
                })
                .collect::<Vec<_>>();
            assert_eq!(hits, expected_hits);
            assert!(schedule(&plan, role, Cache::Cold).is_err());
            assert!(check_reads(role, Cache::Verified, &warm.fetch).is_err());
        }
        assert!(
            mode.authorize(&frozen, &selected, &bank, Some(&[]))
                .is_err()
        );
        assert!(mode.authorize(&frozen, &frozen, &bank, None).is_err());
        for rows in [0, 1, 2, 4, 127, 128] {
            assert!(Selection::parse("score-short-cache-v1", rows).is_err());
        }
        assert!(Selection::ScoreShortFour.cache(512).is_err());
        assert!(Selection::ScoreShort.cache(512).is_err());
        Ok(())
    }

    #[test]
    fn cache_does_not_replace_a_freshly_signed_read_or_carry_between_sessions() {
        let rows = [vec!["a", "b"], vec!["a", "c"], vec!["b", "a"]];
        let cold = schedule_rows(rows.clone(), Cache::Cold);
        let warm = schedule_rows(rows.clone(), Cache::Verified);
        assert_eq!(cold.fetch, ["a", "b", "a", "c", "b", "a"]);
        assert_eq!(warm.fetch, ["a", "b", "c"]);
        assert_eq!(
            warm.uses[2][1],
            ReadUse {
                sequence: 0,
                cache_hit: true
            }
        );
        assert_eq!(schedule_rows(rows, Cache::Verified).fetch, warm.fetch);
        let first = (0..512).map(|id| id.to_string()).collect::<Vec<_>>();
        let rows = [
            first.iter().map(String::as_str).collect(),
            vec!["0", "new", "1"],
        ];
        let bounded = schedule_rows(rows, Cache::Verified);
        assert_eq!(bounded.fetch.len(), 514);
        assert_eq!(
            bounded.uses[1]
                .iter()
                .map(|step| step.sequence)
                .collect::<Vec<_>>(),
            [0, 512, 513]
        );
    }

    #[test]
    #[ignore = "private frozen MT01.3 inputs and page catalogue"]
    fn frozen_campaign_uses_only_bound_misses_and_signed_read_references() -> io::Result<()> {
        let directory =
            std::path::PathBuf::from(std::env::var_os("MT013_FIXTURE_DIR").ok_or_else(bad)?);
        let read = |name| std::fs::read(directory.join(name));
        let rows = read("rows.json")?;
        let bank = read("bank.json")?;
        let catalog = read(CATALOG_FILE)?;
        let selected = Selection::parse("score-four", ROWS)?;
        let plan = selected.authorize(&rows, &rows, &bank, Some(&catalog))?;
        assert_eq!(
            plan.pages.iter().map(|p| p.positions.len()).sum::<usize>(),
            2058
        );
        for (role, cold, warm) in [
            (Role::Rog, 445, 125),
            (Role::Mac, 412, 145),
            (Role::S21, 449, 114),
        ] {
            for (cache, count) in [(Cache::Cold, cold), (Cache::Verified, warm)] {
                let schedule = schedule(&plan, role, cache)?;
                assert_eq!(schedule.fetch.len(), count);
                assert_eq!(
                    schedule
                        .uses
                        .iter()
                        .flatten()
                        .filter(|step| step.cache_hit)
                        .count(),
                    if cache == Cache::Cold { 0 } else { cold - warm }
                );
                let mut grant = CampaignReads {
                    run: "ab".repeat(8),
                    role,
                    cache,
                    reads: schedule.fetch,
                };
                ReadGrant::Campaign(grant.clone()).validate()?;
                let last = grant.reads.len() - 1;
                grant.reads.swap(0, last);
                assert!(ReadGrant::Campaign(grant).validate().is_err());
            }
        }
        let mut bad_pages = catalog;
        bad_pages[0] ^= 1;
        assert!(
            selected
                .authorize(&rows, &rows, &bank, Some(&bad_pages))
                .is_err()
        );
        Ok(())
    }
}
