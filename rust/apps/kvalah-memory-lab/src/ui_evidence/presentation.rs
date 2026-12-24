//! Offline normalization of the pinned PresentMon 2.6.1 target-process CSV.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, io};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresentationAnchors {
    pub csv_sha256: String,
    pub application: String,
    pub renderer_pid: u32,
    pub swap_chain_hex: String,
    #[serde(default)]
    pub display_plane: Option<DisplayPlane>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayPlane {
    pub vidpn_source_id: u32,
    pub layer_index: u32,
}

#[derive(Serialize)]
struct DisplayedFrame {
    present_id: u64,
    cpu_start_qpc: u64,
    display_latency_ms: f64,
    displayed_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_plane: Option<DisplayPlane>,
}

#[derive(Serialize)]
pub struct PresentationReport {
    csv_sha256: String,
    renderer_pid: u32,
    observations_on_expected_swap_chain: usize,
    frames_without_display_observation: usize,
    displayed_frames_without_present_id: usize,
    frames_on_other_swap_chains: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    frames_on_other_display_planes: Option<usize>,
    displayed_frames: Vec<DisplayedFrame>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn chain(value: &str) -> io::Result<u64> {
    let hex = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    u64::from_str_radix(hex, 16)
        .ok()
        .filter(|id| *id != 0)
        .ok_or_else(|| invalid("invalid observed swap chain"))
}

pub fn review(raw: &[u8], anchors: &PresentationAnchors) -> io::Result<PresentationReport> {
    let csv_sha256 = crate::hex(&crate::hash(raw));
    if anchors.csv_sha256 != csv_sha256
        || anchors.renderer_pid == 0
        || anchors.application.is_empty()
    {
        return Err(invalid(
            "presentation stream differs from its external anchors",
        ));
    }
    let expected_chain = chain(&anchors.swap_chain_hex)?;
    let text = std::str::from_utf8(raw).map_err(io::Error::other)?;
    let mut lines = text.strip_prefix('\u{feff}').unwrap_or(text).lines();
    let header: Vec<_> = lines
        .next()
        .ok_or_else(|| invalid("missing PresentMon CSV header"))?
        .split(',')
        .collect();
    let names = [
        "Application",
        "ProcessID",
        "SwapChainAddress",
        "CPUStartQPC",
        "DisplayLatency",
        "DisplayedTime",
        "PresentId",
    ];
    if header.iter().copied().collect::<BTreeSet<_>>().len() != header.len() {
        return Err(invalid("duplicate PresentMon column"));
    }
    let columns: [usize; 7] = names
        .map(|name| header.iter().position(|column| *column == name))
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .and_then(|indices| indices.try_into().ok())
        .ok_or_else(|| invalid("missing QPC or display observation columns"))?;
    let [app, pid, swap, cpu, latency, duration, present_id] = columns;
    let plane_columns = match (
        header.iter().position(|name| *name == "VidPnSourceId"),
        header.iter().position(|name| *name == "LayerIndex"),
    ) {
        (Some(source), Some(layer)) => Some((source, layer)),
        (None, None) if anchors.display_plane.is_none() => None,
        _ => return Err(invalid("missing display plane identity columns")),
    };
    let mut report = PresentationReport {
        csv_sha256,
        renderer_pid: anchors.renderer_pid,
        observations_on_expected_swap_chain: 0,
        frames_without_display_observation: 0,
        displayed_frames_without_present_id: 0,
        frames_on_other_swap_chains: 0,
        frames_on_other_display_planes: anchors.display_plane.map(|_| 0),
        displayed_frames: Vec::new(),
    };
    let mut ids = BTreeSet::new();
    for line in lines {
        let cells: Vec<_> = line.split(',').collect();
        if cells.len() != header.len()
            || cells[pid].parse::<u32>().ok() != Some(anchors.renderer_pid)
            || !cells[app].eq_ignore_ascii_case(&anchors.application)
        {
            return Err(invalid(
                "mixed PID, application or incomplete PresentMon CSV row",
            ));
        }
        if chain(cells[swap])? != expected_chain {
            report.frames_on_other_swap_chains += 1;
            continue;
        }
        let display_plane = if let Some((source, layer)) = plane_columns {
            Some(DisplayPlane {
                vidpn_source_id: cells[source].parse().map_err(io::Error::other)?,
                layer_index: cells[layer].parse().map_err(io::Error::other)?,
            })
        } else {
            None
        };
        if let Some(outside_plane) = &mut report.frames_on_other_display_planes
            && display_plane != anchors.display_plane
        {
            *outside_plane += 1;
            continue;
        }
        report.observations_on_expected_swap_chain += 1;
        let cpu_start_qpc = cells[cpu].parse::<u64>().map_err(io::Error::other)?;
        if cpu_start_qpc == 0 {
            return Err(invalid("missing QPC counter for a recorded frame"));
        }
        if cells[latency] == "NA" && cells[duration] == "NA" {
            report.frames_without_display_observation += 1;
            continue;
        }
        let display_latency_ms = cells[latency].parse::<f64>().map_err(io::Error::other)?;
        let displayed_ms = cells[duration].parse::<f64>().map_err(io::Error::other)?;
        if !display_latency_ms.is_finite()
            || display_latency_ms < 0.
            || !displayed_ms.is_finite()
            || displayed_ms <= 0.
        {
            return Err(invalid("invalid Windows display observation"));
        }
        let present_id = cells[present_id].parse::<u64>().map_err(io::Error::other)?;
        if present_id == 0 {
            report.displayed_frames_without_present_id += 1;
            continue;
        }
        if !ids.insert((display_plane, present_id)) {
            return Err(invalid("ambiguous PresentId on the same display plane"));
        }
        report.displayed_frames.push(DisplayedFrame {
            present_id,
            cpu_start_qpc,
            display_latency_ms,
            displayed_ms,
            display_plane,
        });
    }
    if report.observations_on_expected_swap_chain == 0 {
        return Err(invalid("no rows belong to the expected swap chain"));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAPTURE: &str = concat!(
        "Application,ProcessID,SwapChainAddress,CPUStartQPC,DisplayLatency,DisplayedTime,PresentId\n",
        "msedgewebview2.exe,41,0x6000,17430,2.3040,16.6670,841\n",
        "msedgewebview2.exe,41,0x6000,18000,NA,NA,842\n",
        "msedgewebview2.exe,41,0x6000,18430,5.0000,16.6670,0\n",
        "msedgewebview2.exe,41,0x8000,18960,3.1000,16.6670,843\n",
    );

    fn anchors(csv: &[u8]) -> PresentationAnchors {
        PresentationAnchors {
            csv_sha256: crate::hex(&crate::hash(csv)),
            application: "msedgewebview2.exe".into(),
            renderer_pid: 41,
            swap_chain_hex: "6000".into(),
            display_plane: None,
        }
    }

    #[test]
    fn observes_only_displayed_frames_with_a_unique_id_on_the_bound_swap_chain() {
        let anchor = anchors(CAPTURE.as_bytes());
        let result = review(CAPTURE.as_bytes(), &anchor).unwrap();
        assert_eq!(result.displayed_frames.len(), 1);
        assert_eq!(result.displayed_frames[0].present_id, 841);
        assert_eq!(result.frames_without_display_observation, 1);
        assert_eq!(result.displayed_frames_without_present_id, 1);
        assert_eq!(result.frames_on_other_swap_chains, 1);
        assert!(review(CAPTURE.trim_end().as_bytes(), &anchor).is_err());
        for changed in [
            CAPTURE.replace(",41,0x6000,17430", ",92,0x6000,17430"),
            CAPTURE.replace("DisplayLatency", "FrameTime"),
            CAPTURE.replace("NA,NA,842", "1.00,16.67,841"),
            CAPTURE.replace("2.3040,16.6670,841", "2.3040,NA,841"),
        ] {
            assert!(review(changed.as_bytes(), &anchors(changed.as_bytes())).is_err());
        }
    }

    #[test]
    fn display_ids_are_scoped_to_the_vidpn_source_and_layer() {
        let csv = concat!(
            "Application,ProcessID,SwapChainAddress,CPUStartQPC,DisplayLatency,DisplayedTime,PresentId,VidPnSourceId,LayerIndex\n",
            "msedgewebview2.exe,41,0x6000,17430,2.3040,16.6670,841,0,1\n",
            "msedgewebview2.exe,41,0x6000,17830,2.3040,16.6670,841,1,1\n",
            "msedgewebview2.exe,41,0x6000,18230,2.3040,16.6670,841,1,2\n",
        );
        let mut expected = anchors(csv.as_bytes());
        let all = review(csv.as_bytes(), &expected).unwrap();
        assert_eq!(all.displayed_frames.len(), 3);
        let plane = DisplayPlane {
            vidpn_source_id: 1,
            layer_index: 1,
        };
        expected.display_plane = Some(plane);
        let filtered = review(csv.as_bytes(), &expected).unwrap();
        assert_eq!(filtered.frames_on_other_display_planes, Some(2));
        assert_eq!(filtered.displayed_frames.len(), 1);
        assert_eq!(filtered.displayed_frames[0].display_plane, Some(plane));
        assert_eq!(filtered.displayed_frames[0].cpu_start_qpc, 17830);

        let duplicate = csv.replace(",841,1,2", ",841,1,1");
        expected.csv_sha256 = crate::hex(&crate::hash(duplicate.as_bytes()));
        assert!(review(duplicate.as_bytes(), &expected).is_err());
        expected.csv_sha256 = crate::hex(&crate::hash(CAPTURE.as_bytes()));
        assert!(review(CAPTURE.as_bytes(), &expected).is_err());
    }
}
