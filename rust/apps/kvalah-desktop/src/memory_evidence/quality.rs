//! Assemble one candidate's [0] reproduction and the original archived controls.
use super::{CAPTURE_ACCEPTED_RECEIPT, publish_once, read_closed_reference, read_member};
use kvalah_memory_lab::{
    archived_quality::{self, QualityAnchor},
    campaign_evidence::{self, Anchors},
    pilot_score::parse_unique_json,
    short_campaign,
    short_pages::{PROTOCOL, Selection},
};
use kvalah_protocol::hash::sha256;
use kvalah_storage::Directory;
use serde_json::{Value, json};
use std::{collections::BTreeMap, ffi::OsString, io, path::Path};

const ACCEPTED: &str = "quality-one-accepted.json";
const CATALOG: &str = "quality-catalog.json";
const QUALITY: &str = "quality.json";

fn read(dir: &Directory, name: &str, limit: u64) -> io::Result<Vec<u8>> {
    dir.read(name, limit)
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing quality source ({name})"),
            )
        })
}

fn anchor<'a>(anchors: &'a Anchors, build: &[u8]) -> io::Result<&'a QualityAnchor> {
    let expected = anchors.quality_probe.as_ref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "independent quality source pins missing",
        )
    })?;
    let build = parse_unique_json(build)?;
    let declared: QualityAnchor = serde_json::from_value(build["quality_probe"].clone())?;
    if &declared != expected || expected.qualification.desktop != anchors.scope.desktop {
        return Err(io::Error::other(
            "quality pins differ from the candidate build",
        ));
    }
    Ok(expected)
}

fn derive(
    authority: &Directory,
    anchors: &Anchors,
    anchor: &QualityAnchor,
    accepted: &[u8],
    catalog: &[u8],
) -> io::Result<Value> {
    let qualification = &anchor.qualification;
    let receipt = parse_unique_json(accepted)?;
    if qualification.selection != Selection::ScoreShort
        || receipt["binding"]["input"] != Selection::ScoreShort.input()
        || receipt["binding"]["protocol"] != PROTOCOL
    {
        return Err(io::Error::other(
            "quality receipt input or protocol differs from frozen [0]",
        ));
    }
    let (_, page, _) = Selection::ScoreShort.source_page(0)?;
    let matched = short_campaign::verify_qualification_scores(
        accepted,
        qualification,
        &read_closed_reference(authority)?,
        Some(catalog),
    )?;
    let source = authority
        .child("quality-controls", false)
        .map_err(io::Error::other)?;
    let archived = archived_quality::verify(&anchor.archive, catalog, |name| {
        read(&source, name, 512 * 1024)
    })?;
    let mut document = serde_json::to_value(archived)?;
    document["scope"] = serde_json::to_value(&anchors.scope)?;
    document["target_sha256"] = json!(archived_quality::TARGET);
    document["status"] = json!(matched.quality_status);
    document["primary"] = serde_json::to_value(qualification)?;
    document["short_check"] = json!({
        "commit":anchors.scope.commit,"action":"score-short","rows":matched.matched_choices,
        "matched_values":matched.matched_scores,"matched_pages":matched.matched_pages,"page":page,
    });
    Ok(document)
}

pub(crate) fn primary(
    evidence: &Directory,
    authority: &Directory,
    documents: &BTreeMap<String, Vec<u8>>,
    anchors: &Anchors,
) -> io::Result<()> {
    let document = parse_unique_json(
        documents
            .get("quality")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "quality document missing"))?,
    )?;
    let expected = anchor(
        anchors,
        documents.get("build").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "build document missing for quality",
            )
        })?,
    )?;
    let observed = derive(
        authority,
        anchors,
        expected,
        &read(evidence, ACCEPTED, 32768)?,
        &read(evidence, CATALOG, 128 * 1024)?,
    )?;
    if document != observed {
        return Err(io::Error::other(
            "quality report differs from archived controls or signed [0]",
        ));
    }
    Ok(())
}

pub(crate) fn stage(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let [
        Some(capture),
        Some(catalog),
        Some(evidence),
        Some(anchors),
        Some(authority),
        None,
    ] = [
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
    ]
    else {
        return Err(io::Error::other(
            "expected [0] capture, frozen catalog, evidence directory, independent anchors and closed reference directory",
        ));
    };
    let open = |path: &OsString| Directory::open(Path::new(path)).map_err(io::Error::other);
    let capture = open(&capture)?;
    let evidence = open(&evidence)?;
    let authority = open(&authority)?;
    let accepted = read(&capture, CAPTURE_ACCEPTED_RECEIPT, 32768)?;
    let catalog = read_member(Path::new(&catalog), 128 * 1024)?;
    let anchors: Anchors = serde_json::from_slice(&read_member(Path::new(&anchors), 128 * 1024)?)?;
    let build = read(&evidence, "build.json", 128 * 1024)?;
    let expected = anchor(&anchors, &build)?;
    let document = derive(&authority, &anchors, expected, &accepted, &catalog)?;
    let encoded = serde_json::to_vec_pretty(&document)?;
    let review = campaign_evidence::inspect(
        &anchors,
        &BTreeMap::from([("build".into(), build), ("quality".into(), encoded.clone())]),
    );
    if review.verified_summaries != 2 {
        return Err(io::Error::other(
            "build or quality replay differs from the registered qualification requirements",
        ));
    }
    publish_once(&evidence, ACCEPTED, &accepted)?;
    publish_once(&evidence, CATALOG, &catalog)?;
    publish_once(&evidence, QUALITY, &encoded)?;
    println!(
        "{}",
        json!({
            "written":QUALITY,"sha256":sha256(&encoded).to_string(),"FULL_RUN_ALLOWED":false,
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an archived signed [0] and closed control sources"]
    fn archived_qualification_stages_quality_and_rejects_relabelled_controls() -> io::Result<()> {
        let fixture = std::path::PathBuf::from(
            std::env::var_os("MT013_ARCHIVED_QUALITY_STAGE")
                .ok_or_else(|| io::Error::other("MT013_ARCHIVED_QUALITY_STAGE was not set"))?,
        );
        let output = tempfile::tempdir()?;
        let evidence = Directory::open(output.path()).map_err(io::Error::other)?;
        let build = read_member(&fixture.join("build.json"), 128 * 1024)?;
        publish_once(&evidence, "build.json", &build)?;
        let source = fixture.join("capture");
        let catalog = fixture.join(CATALOG);
        let pins = fixture.join("anchors.json");
        let closed = fixture.join("closed");
        let run = || {
            stage(
                [
                    source.as_path(),
                    catalog.as_path(),
                    output.path(),
                    pins.as_path(),
                    closed.as_path(),
                ]
                .into_iter()
                .map(|path| path.as_os_str().to_owned()),
            )
        };
        run()?;
        run()?;
        let mut anchors: Anchors = serde_json::from_slice(&read_member(&pins, 128 * 1024)?)?;
        let authority = Directory::open(&closed).map_err(io::Error::other)?;
        let quality = read(&evidence, QUALITY, 128 * 1024)?;
        let mut documents = BTreeMap::from([("build".into(), build), ("quality".into(), quality)]);
        primary(&evidence, &authority, &documents, &anchors)?;
        let original = documents["quality"].clone();
        let mut relabelled = parse_unique_json(&original)?;
        relabelled["archived_trials"]["exactresume"]["pages_exact"] = json!(127);
        documents.insert("quality".into(), serde_json::to_vec(&relabelled)?);
        assert!(primary(&evidence, &authority, &documents, &anchors).is_err());
        documents.insert("quality".into(), original);
        anchors
            .quality_probe
            .as_mut()
            .unwrap()
            .qualification
            .frame_key = "wrong-key".into();
        assert!(primary(&evidence, &authority, &documents, &anchors).is_err());
        assert!(!output.path().join("INDEX.json").exists());
        Ok(())
    }
}
