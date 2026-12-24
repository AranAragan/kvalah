//! Frozen MT01 inputs and their ordered content-addressed pages.
use crate::{Hash, LEN, bad, campaign, check, hash, hex, parse_id, ui_qualification, vector};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, io};

pub const FROZEN_ROWS: &str = "bbeefd6e3b5ea8522633db74af125df21a22221143e085db98a2de324beef1f1";
pub const BANK: &str = "9f91b1da22d6cd07696a3bc454ef4743221af37b0e89fee609a0bceb58aa7681";
pub const PROTOCOL: &str = "728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51";
const ONE: &str = "2060a6fafbf43a1ce7c0145463810776701f725aa85d72ae1dc3689979a052d5";
const THREE: &str = "0adb8c76a8584697107ac5fc2e0dfb03c006166ef88eb58f3d7add1682357a4f";
const PAGES: [&str; 4] = [
    "00e7ac728409662ce156f993926561321b4a190b2d4040db94cd2af1e91b082a",
    "c60139a72ba948d6f60220464404bbb0028815899d3357544006cf88f819b1ec",
    "04c0fc1d6158c82a54dbde607c116e91cc468c0d71031fa6640d9f6be9c5aea7",
    "c09130fe8f5075ce04dc0e08b3ec6f4be846a427ea5aa26ff1450897417cbc7c",
];
const COUNTS: [usize; 4] = [7, 96, 7, 18];
const READS: [[usize; 4]; 4] = [[2, 3, 2, 0], [9, 11, 10, 10], [3, 2, 1, 1], [6, 1, 4, 4]];
const ALL: [usize; campaign::ROWS] = {
    let mut indices = [0; campaign::ROWS];
    let mut i = 0;
    while i < indices.len() {
        indices[i] = i;
        i += 1;
    }
    indices
};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Selection {
    ScoreShort,
    ScoreShortFour,
    ScoreShortCacheV1,
    ScoreUiQualificationV1,
    ScoreFour,
}

impl Selection {
    pub fn parse(mode: &str, rows: usize) -> io::Result<Self> {
        match (mode, rows) {
            ("score-short", 1) => Ok(Self::ScoreShort),
            ("score-short-four", 3) => Ok(Self::ScoreShortFour),
            ("score-short-cache-v1", 3) => Ok(Self::ScoreShortCacheV1),
            (ui_qualification::MODE, ui_qualification::COUNT) => Ok(Self::ScoreUiQualificationV1),
            ("score-four", campaign::ROWS) => Ok(Self::ScoreFour),
            _ => Err(bad()),
        }
    }

    pub fn input(self) -> &'static str {
        match self {
            Self::ScoreShort => ONE,
            Self::ScoreShortFour | Self::ScoreShortCacheV1 => THREE,
            Self::ScoreUiQualificationV1 => ui_qualification::SUBSET,
            Self::ScoreFour => FROZEN_ROWS,
        }
    }

    pub fn indices(self) -> &'static [usize] {
        match self {
            Self::ScoreShort => &[0],
            Self::ScoreShortFour | Self::ScoreShortCacheV1 => &[1, 2, 3],
            Self::ScoreUiQualificationV1 => &ui_qualification::INDICES,
            Self::ScoreFour => &ALL,
        }
    }

    pub fn is_campaign(self) -> bool {
        matches!(self, Self::ScoreFour)
    }

    pub fn catalog_file(self) -> Option<&'static str> {
        match self {
            Self::ScoreFour => Some(campaign::CATALOG_FILE),
            Self::ScoreUiQualificationV1 => Some(ui_qualification::CATALOG_FILE),
            _ => None,
        }
    }

    pub fn cache(self, capacity: u32) -> io::Result<Option<campaign::Cache>> {
        match (self, capacity) {
            (Self::ScoreShort | Self::ScoreShortFour, 0) => Ok(None),
            (Self::ScoreShortCacheV1, 512) => Ok(Some(campaign::Cache::Verified)),
            (Self::ScoreUiQualificationV1, 0) => Ok(Some(campaign::Cache::Cold)),
            (Self::ScoreFour, 0 | 512) => Ok(Some(campaign::Cache::try_from(capacity as u16)?)),
            _ => Err(bad()),
        }
    }

    pub fn input_limit(self) -> u64 {
        if self.is_campaign() {
            1024 * 1024
        } else {
            256 * 1024
        }
    }

    /// Pinned source index, page digest and fragment count for one ordinal.
    pub fn source_page(self, ordinal: usize) -> io::Result<(usize, &'static str, usize)> {
        let source_index = *self.indices().get(ordinal).ok_or_else(bad)?;
        let digest = *PAGES
            .get(source_index)
            .filter(|_| self.catalog_file().is_none())
            .ok_or_else(bad)?;
        Ok((source_index, digest, COUNTS[source_index]))
    }

    pub fn authorize(
        self,
        frozen: &[u8],
        selected: &[u8],
        bank: &[u8],
        catalog: Option<&[u8]>,
    ) -> io::Result<Plan> {
        check(hash(frozen) == parse_id(FROZEN_ROWS)?)?;
        let source: Vec<Value> = serde_json::from_slice(frozen)?;
        check(source.len() == 128)?;
        let rows = self.rows(selected)?;
        check(
            self.indices()
                .iter()
                .zip(&rows)
                .all(|(i, row)| &source[*i] == row),
        )?;
        self.plan(selected, bank, catalog)
    }

    fn rows(self, selected: &[u8]) -> io::Result<Vec<Value>> {
        check(hash(selected) == parse_id(self.input())?)?;
        let rows: Vec<Value> = serde_json::from_slice(selected)?;
        check(
            rows.len() == self.indices().len() && rows.iter().all(|row| row.get("label").is_none()),
        )?;
        Ok(rows)
    }

    /// Derive the same pinned plan inside the consumer without exposing the source vectors.
    pub fn plan(self, selected: &[u8], bank: &[u8], catalog: Option<&[u8]>) -> io::Result<Plan> {
        let catalog = match (self.catalog_file().is_some(), catalog) {
            (true, Some(raw)) => Some(campaign::catalog_for(self, raw)?),
            (false, None) => None,
            _ => return Err(bad()),
        };
        check(hash(bank) == parse_id(BANK)?)?;
        let bank: Value = serde_json::from_slice(bank)?;
        check(bank["protocol"] == PROTOCOL)?;
        let index = bank["ids"]
            .as_object()
            .filter(|ids| ids.len() == 1200)
            .ok_or_else(bad)?;
        let context = parse_id(PROTOCOL)?;
        let mut pages = Vec::new();
        for (ordinal, (&source_index, row)) in
            self.indices().iter().zip(self.rows(selected)?).enumerate()
        {
            let groups: Vec<Vec<String>> = serde_json::from_value(row["query"].clone())?;
            check(groups.len() <= 192)?;
            let mut positions = Vec::new();
            for key in groups
                .iter()
                .filter_map(|group| group.iter().find(|key| index.contains_key(*key)))
            {
                let key_bytes = parse_id(key)?;
                let role = Role::ALL
                    .into_iter()
                    .max_by_key(|role| {
                        hash(
                            &[
                                b"MT01/placement/v1".as_slice(),
                                &context,
                                &key_bytes,
                                role.name().as_bytes(),
                            ]
                            .concat(),
                        )
                    })
                    .ok_or_else(bad)?;
                let object = index[key].as_str().ok_or_else(bad)?;
                parse_id(object)?;
                positions.push(Position {
                    role,
                    object: object.into(),
                });
            }
            let row = row["hash"].as_str().ok_or_else(bad)?;
            let digest = if let Some(full) = &catalog {
                let expected = &full[ordinal];
                check(
                    expected.source_index == source_index
                        && expected.positions == positions.len()
                        && expected.row == row,
                )?;
                &expected.sha256
            } else {
                check(positions.len() == COUNTS[source_index])?;
                PAGES[source_index]
            };
            let page = Page {
                source_index,
                row: row.into(),
                digest: digest.into(),
                positions,
            };
            parse_id(&page.row)?;
            if catalog.is_none() {
                check(
                    Role::ALL
                        .into_iter()
                        .map(|role| page.ordered_reads(role).len())
                        .eq(READS[source_index]),
                )?;
            }
            pages.push(page);
        }
        Ok(Plan {
            selection: self,
            pages,
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Msi,
    Rog,
    Mac,
    S21,
}

impl Role {
    pub const ALL: [Self; 4] = [Self::Msi, Self::Rog, Self::Mac, Self::S21];

    pub fn name(self) -> &'static str {
        match self {
            Self::Msi => "msi",
            Self::Rog => "rog",
            Self::Mac => "mac",
            Self::S21 => "s21",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Position {
    pub role: Role,
    pub object: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub source_index: usize,
    pub row: String,
    pub digest: String,
    pub positions: Vec<Position>,
}

impl Page {
    pub fn ordered_reads(&self, role: Role) -> Vec<&str> {
        let mut seen = BTreeSet::new();
        self.positions
            .iter()
            .filter_map(|entry| {
                (entry.role == role && seen.insert(&entry.object)).then_some(entry.object.as_str())
            })
            .collect()
    }

    pub fn assemble(
        &self,
        mut read: impl FnMut(Role, Hash) -> io::Result<Vec<u8>>,
    ) -> io::Result<Vec<u8>> {
        check(!self.positions.is_empty() && self.positions.len() <= 192)?;
        let mut page = Vec::with_capacity(self.positions.len() * LEN);
        for entry in &self.positions {
            let id = parse_id(&entry.object)?;
            let bytes = read(entry.role, id)?;
            vector(&bytes, &id)?;
            page.extend_from_slice(&bytes);
        }
        check(hash(&page) == parse_id(&self.digest)?)?;
        Ok(page)
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum StoreReadClock {
    WindowsQpc,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StoreReadObservation {
    pub pid: u32,
    pub object: String,
    pub bytes: usize,
    pub started_ns: u64,
    pub finished_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clock: Option<StoreReadClock>,
}

impl StoreReadObservation {
    #[cfg(windows)]
    pub(crate) fn measure(
        object: &str,
        read: impl FnOnce() -> io::Result<Vec<u8>>,
    ) -> io::Result<(Vec<u8>, Self)> {
        use kvalah_platform::appcontainer::monotonic_ns;
        let started = monotonic_ns()?;
        let bytes = read()?;
        let finished = monotonic_ns()?;
        vector(&bytes, &parse_id(object)?)?;
        let result = Self {
            pid: std::process::id(),
            object: object.into(),
            bytes: bytes.len(),
            started_ns: started,
            finished_ns: finished,
            clock: Some(StoreReadClock::WindowsQpc),
        };
        result.verify(std::process::id(), object)?;
        Ok((bytes, result))
    }

    pub fn verify(&self, pid: u32, object: &str) -> io::Result<()> {
        parse_id(object)?;
        check(
            self.pid == pid
                && pid != 0
                && self.object == object
                && self.bytes == LEN
                && self.started_ns <= self.finished_ns,
        )
    }

    pub fn verify_qpc_lifetime(
        &self,
        before_resume_ns: u64,
        exit_observed_ns: u64,
        job_empty_observed_ns: u64,
    ) -> io::Result<()> {
        if self.clock == Some(StoreReadClock::WindowsQpc)
            && before_resume_ns > 0
            && before_resume_ns <= self.started_ns
            && self.started_ns <= self.finished_ns
            && self.finished_ns <= exit_observed_ns
            && exit_observed_ns <= job_empty_observed_ns
        {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fragment reading does not fit the observed AppContainer QPC lifetime",
            ))
        }
    }
}

#[cfg(test)]
#[test]
fn store_read_observation_checks_pid_object_size_and_clock_order() -> io::Result<()> {
    let first = "a".repeat(64);
    let mut observed = StoreReadObservation {
        pid: 16,
        object: first.clone(),
        bytes: LEN,
        started_ns: 10,
        finished_ns: 20,
        clock: None,
    };
    observed.verify(16, &first)?;
    assert!(observed.verify_qpc_lifetime(10, 20, 21).is_err());
    let legacy = serde_json::to_vec(&observed)?;
    assert!(!String::from_utf8_lossy(&legacy).contains("clock"));
    observed.clock = Some(StoreReadClock::WindowsQpc);
    observed.verify_qpc_lifetime(9, 20, 21)?;
    assert!(observed.verify_qpc_lifetime(11, 20, 21).is_err());
    assert!(observed.verify_qpc_lifetime(9, 19, 21).is_err());
    assert!(observed.verify_qpc_lifetime(9, 21, 20).is_err());
    assert!(observed.verify(17, &first).is_err());
    assert!(observed.verify(16, &"b".repeat(64)).is_err());
    observed.finished_ns = 8;
    assert!(observed.verify(16, &first).is_err());
    Ok(())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub selection: Selection,
    pub pages: Vec<Page>,
}

impl Plan {
    pub fn reads(&self, role: Role) -> Vec<String> {
        self.pages
            .iter()
            .flat_map(|page| page.ordered_reads(role))
            .map(str::to_owned)
            .collect()
    }

    pub fn page_proof(&self, bodies: impl IntoIterator<Item = Vec<u8>>) -> io::Result<Vec<String>> {
        let mut bodies = bodies.into_iter();
        let mut verified = Vec::new();
        for page in &self.pages {
            let bytes = bodies.next().ok_or_else(bad)?;
            let digest = hex(&hash(&bytes));
            let (fragments, trailing) = bytes.as_chunks::<LEN>();
            check(
                digest == page.digest
                    && trailing.is_empty()
                    && fragments.len() == page.positions.len(),
            )?;
            for (position, fragment) in page.positions.iter().zip(fragments) {
                vector(fragment, &parse_id(&position.object)?)?;
            }
            verified.push(digest);
        }
        check(bodies.next().is_none())?;
        Ok(verified)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_ui_workload_cannot_be_treated_as_short_or_full() {
        let selection = Selection::parse(ui_qualification::MODE, 32).unwrap();
        assert_eq!(selection, Selection::ScoreUiQualificationV1);
        assert!(!selection.is_campaign());
        assert_eq!(
            selection.catalog_file(),
            Some(ui_qualification::CATALOG_FILE)
        );
        assert_eq!(selection.indices(), &ui_qualification::INDICES);
        assert!(selection.source_page(0).is_err());
        assert_eq!(selection.cache(0).unwrap(), Some(campaign::Cache::Cold));
        assert!(selection.cache(512).is_err());
        assert!(selection.plan(b"[]", b"{}", None).is_err());
        assert!(Selection::parse(ui_qualification::MODE, 3).is_err());
        assert!(Selection::parse(ui_qualification::MODE, 33).is_err());
        assert!(Selection::parse(ui_qualification::MODE, 128).is_err());
        assert!(Selection::parse("score-four", 32).is_err());
    }

    #[test]
    fn only_the_frozen_one_and_three_are_short() {
        for n in [0, 1, 2, 4, 5, 64, 127, 128, usize::MAX] {
            assert!(Selection::parse("score-short-four", n).is_err());
        }
        assert!(Selection::parse("score-short", 3).is_err());
        assert!(Selection::parse("score-four", 3).is_err());
        assert!(Selection::parse("score-four", 127).is_err());
        assert!(Selection::parse("score-four", 129).is_err());
        assert!(Selection::parse("score-local", 128).is_err());
        assert!(Selection::ScoreFour.plan(b"[]", b"{}", None).is_err());
        assert!(
            Selection::ScoreFour
                .plan(b"[]", b"{}", Some(b"{}"))
                .is_err()
        );
        assert!(
            Selection::ScoreShort
                .plan(b"[]", b"{}", Some(b"{}"))
                .is_err()
        );
        assert_eq!(Selection::parse("score-four", 128).unwrap().indices(), &ALL);
        assert_eq!(Selection::parse("score-short", 1).unwrap().indices(), &[0]);
        assert_eq!(
            Selection::parse("score-short-four", 3).unwrap().indices(),
            &[1, 2, 3]
        );
        assert_eq!(Selection::ScoreShort.source_page(0).unwrap().0, 0);
        assert_eq!(Selection::ScoreShort.source_page(0).unwrap().2, 7);
        assert!(Selection::ScoreShort.source_page(1).is_err());
        assert_eq!(Selection::ScoreShortFour.source_page(2).unwrap().0, 3);
        assert_eq!(Selection::ScoreShortFour.source_page(1).unwrap().2, 7);
        assert!(Selection::ScoreShortFour.rows(br#"[{}, {}, {}]"#).is_err());
    }

    #[test]
    fn ordered_page_preserves_duplicate_positions_and_rejects_source_or_bytes() -> io::Result<()> {
        let a = vec![0; LEN];
        let b = vec![1; LEN];
        let a_key = hash(&a);
        let b_key = hash(&b);
        let expected = [&a[..], &b[..], &a[..]].concat();
        let mut page = Page {
            source_index: 0,
            row: "0".repeat(64),
            digest: hex(&hash(&expected)),
            positions: [(Role::Rog, a_key), (Role::Mac, b_key), (Role::Rog, a_key)]
                .into_iter()
                .map(|(role, id)| Position {
                    role,
                    object: hex(&id),
                })
                .collect(),
        };
        assert_eq!(page.ordered_reads(Role::Rog), [hex(&a_key)]);
        let read = |role, id| match (role, id) {
            (Role::Rog, v) if v == a_key => Ok(a.clone()),
            (Role::Mac, v) if v == b_key => Ok(b.clone()),
            _ => Err(bad()),
        };
        assert_eq!(page.assemble(read)?, expected);
        assert!(page.assemble(|_, _| Ok(vec![0; LEN - 1])).is_err());
        let mut proof = Plan {
            selection: Selection::ScoreShort,
            pages: vec![page.clone()],
        };
        assert_eq!(proof.page_proof([expected.clone()])?, [page.digest.clone()]);
        let mut trailing = expected;
        trailing.push(0);
        proof.pages[0].digest = hex(&hash(&trailing));
        assert!(proof.page_proof([trailing]).is_err());
        let swapped = [&b[..], &a[..], &a[..]].concat();
        proof.pages[0].digest = hex(&hash(&swapped));
        assert!(proof.page_proof([swapped]).is_err());
        page.positions[0].role = Role::Mac;
        assert!(page.assemble(read).is_err());
        page.positions[0].role = Role::Rog;
        page.positions.swap(0, 1);
        assert!(page.assemble(read).is_err());
        Ok(())
    }
}
