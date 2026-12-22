//! Frozen MT01.3 placement and per-connection read order.
use crate::{
    bad, check, hash, parse_id,
    short_pages::{Plan, Role},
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
    check(hash(raw) == parse_id(CATALOG_PIN)?)?;
    let catalog: Catalog = serde_json::from_slice(raw)?;
    check(catalog.schema == 1 && catalog.pages.len() == ROWS)?;
    for (ordinal, page) in catalog.pages.iter().enumerate() {
        check(page.source_index == ordinal && (1..=192).contains(&page.positions))?;
        parse_id(&page.row)?;
        parse_id(&page.sha256)?;
    }
    Ok(catalog.pages)
}

pub(crate) fn proof_catalog(pages: &[Value]) -> io::Result<Vec<PageIdentity>> {
    check(pages.len() == ROWS)?;
    let pages = pages
        .iter()
        .enumerate()
        .map(|(i, page)| {
            check(page["i"] == i && page["source_index"] == i)?;
            Ok(PageIdentity {
                positions: page["positions"].as_array().ok_or_else(bad)?.len(),
                row: page["row"].as_str().ok_or_else(bad)?.to_owned(),
                sha256: page["row_digest"].as_str().ok_or_else(bad)?.to_owned(),
                source_index: i,
            })
        })
        .collect::<io::Result<_>>()?;
    let mut encoded = serde_json::to_vec(&Catalog { pages, schema: 1 })?;
    encoded.push(b'\n');
    catalog(&encoded)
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

fn schedule_rows<'a>(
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
    check(plan.selection.is_campaign() && plan.pages.len() == ROWS)?;
    let result = schedule_rows(
        plan.pages.iter().map(|page| page.ordered_reads(role)),
        cache,
    );
    check_reads(role, cache, &result.fetch)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CampaignReads, ReadGrant, short_pages::Selection};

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
