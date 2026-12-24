//! Scoped management of the already-authorized Android device.
use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use kvalah_memory_lab::{
    android_control::{self, Status},
    campaign_readiness::{self, MobileStart, UiMobileStart},
};
use std::net::{SocketAddrV4, TcpStream};

const PACKAGE: &str = "lab.kvalah.mt01";
const MAX_OUTPUT: u64 = 256 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    version: u32,
    adb: PathBuf,
    adb_sha256: String,
    serial: String,
    peer: String,
    endpoint: SocketAddrV4,
    apk_sha256: String,
    native_sha256: String,
    protocol: String,
}

fn pin(pin: &str) -> bool {
    pin.len() == 64 && pin.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn apk_path(value: &str) -> io::Result<&str> {
    let path = value.trim().strip_prefix("package:").ok_or_else(invalid)?;
    ensure(
        path.starts_with("/data/app/")
            && path.ends_with("/base.apk")
            && path.contains(PACKAGE)
            && !path.split('/').any(|part| part == "." || part == "..")
            && path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._=~+-".contains(&b)),
        "S21 package has no unambiguous installed base APK",
    )?;
    Ok(path)
}

fn default_display_on(display: &str) -> bool {
    let mut defaults = display
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Display id 0:"));
    let Some(primary) = defaults.next() else {
        return false;
    };
    if defaults.next().is_some() || !primary.ends_with("}, isValid=true") {
        return false;
    }
    let Some((info, _)) = primary
        .strip_prefix(" DisplayInfo{\"")
        .and_then(|row| row.rsplit_once("}, DisplayMetrics{"))
    else {
        return false;
    };
    let Some((_, fields)) = info.split_once("\", ") else {
        return false;
    };
    let has = |name, expected| {
        let mut values = fields
            .split(", ")
            .filter_map(|field| field.strip_prefix(name));
        values.next() == Some(expected) && values.next().is_none()
    };
    has("displayId ", "0")
        && has("type ", "INTERNAL")
        && has("state ", "ON")
        && has("committedState ", "ON")
}

fn unlocked(power: &str, display: &str, keyguard: &str, trust: &str) -> bool {
    let mut showing = keyguard
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("showing="));
    let mut current = trust
        .lines()
        .filter(|line| line.contains("(current)") && line.contains("deviceLocked="));
    default_display_on(display)
        && power
            .lines()
            .map(str::trim)
            .any(|line| line == "mWakefulness=Awake")
        && showing.next() == Some("showing=false")
        && showing.next().is_none()
        && current.next().is_some_and(|line| {
            let mut locks = line
                .split(|ch: char| ch.is_ascii_whitespace() || matches!(ch, ',' | '(' | ')'))
                .filter(|field| field.starts_with("deviceLocked="));
            locks.next() == Some("deviceLocked=0") && locks.next().is_none()
        })
        && current.next().is_none()
}

fn read_command(enrolled: &Enrollment, deadline: Instant, args: &[&str]) -> io::Result<String> {
    adb_query(enrolled, deadline, &["-s", &enrolled.serial], args)
}

fn adb_query(
    enrolled: &Enrollment,
    deadline: Instant,
    selector: &[&str],
    args: &[&str],
) -> io::Result<String> {
    current_adb_reply(Instant::now(), deadline)?;
    let mut cmd = Command::new(&enrolled.adb);
    cmd.args(["-H", "127.0.0.1", "-P", "5037"])
        .args(selector)
        .args(args)
        .env_remove("ADB_SERVER_SOCKET")
        .env_remove("ANDROID_ADB_SERVER_ADDRESS")
        .env_remove("ANDROID_ADB_SERVER_PORT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = OwnedProcess::spawn(cmd)?;
    let (input, output, errors) = child.take_pipes()?;
    drop(input);
    let reader = thread::spawn(move || {
        let mut body = Vec::new();
        output.take(MAX_OUTPUT + 1).read_to_end(&mut body)?;
        Ok::<_, io::Error>(body)
    });
    let errs = thread::spawn(move || io::copy(&mut errors.take(MAX_OUTPUT), &mut io::sink()));
    let wait = (|| {
        loop {
            if let Some(status) = child.try_wait()? {
                let observed = Instant::now();
                child.drain_after_exit(Duration::from_millis(500))?;
                current_adb_reply(observed, deadline)?;
                return ensure(status.success(), "S21 management query refused");
            }
            if Instant::now() >= deadline {
                child.terminate()?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "S21 management observation expired",
                ));
            }
            thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20)),
            );
        }
    })();
    drop(child);
    wait?;
    let body = reader.join().map_err(|_| invalid())??;
    errs.join().map_err(|_| invalid())??;
    ensure(
        body.len() as u64 <= MAX_OUTPUT,
        "S21 management observation exceeds its bound",
    )?;
    let response = String::from_utf8(body).map_err(io::Error::other)?;
    current_adb_reply(Instant::now(), deadline)?;
    Ok(response)
}

fn current_adb_reply(observed: Instant, deadline: Instant) -> io::Result<()> {
    if observed >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "S21 management observation expired",
        ));
    }
    Ok(())
}

fn enrollment(authority: &Directory) -> io::Result<Enrollment> {
    let raw = authority
        .read("mt012-s21-enrollment.json", 4096)
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::other("registered S21 management binding is absent from host authority")
        })?;
    Ok(serde_json::from_slice(&raw)?)
}

pub(super) fn verify_build(
    authority: &Directory,
    expected: &fragment::Plan,
    apk: &str,
    native: &str,
) -> io::Result<()> {
    let enrolled = enrollment(authority)?;
    ensure(
        enrolled.version == 1
            && enrolled.peer == expected.peer
            && enrolled.endpoint == expected.endpoint
            && enrolled.apk_sha256 == apk
            && enrolled.native_sha256 == native,
        "campaign evidence does not bind the enrolled Android images",
    )
}

fn verified_installation(
    authority: &Directory,
    expected: &fragment::Plan,
    protocol: &str,
    session: &lab::Session,
) -> io::Result<(Enrollment, Instant)> {
    let enrolled = enrollment(authority)?;
    ensure(
        enrolled.version == 1
            && session.anchored
            && enrolled.peer == expected.peer
            && enrolled.endpoint == expected.endpoint
            && enrolled.protocol == protocol
            && pin(&enrolled.apk_sha256)
            && pin(&enrolled.native_sha256)
            && enrolled.serial.len() <= 80
            && enrolled
                .serial
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && enrolled
                .serial
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b":._-".contains(&b))
            && enrolled.adb.is_absolute()
            && fragment::digest_file(&enrolled.adb)? == enrolled.adb_sha256,
        "S21 management binding differs from the enrolled peer, route or artifact",
    )?;
    // The product never starts, restarts or reconfigures ADB. It can only
    // consult the existing authorized local management server.
    TcpStream::connect_timeout(&([127, 0, 0, 1], 5037).into(), Duration::from_millis(500))?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let query = |args: &[&str]| read_command(&enrolled, deadline, args);
    let shell = |args: &[&str]| {
        let cmd = [["shell", "-T"].as_slice(), args].concat();
        query(&cmd)
    };
    ensure(
        query(&["get-state"])?.trim() == "device"
            && query(&["get-serialno"])?.trim() == enrolled.serial
            && shell(&["getprop", "ro.product.model"])?.trim() == "SM-G991B",
        "registered Galaxy S21 is unavailable over authorized ADB",
    )?;
    let location = shell(&["pm", "path", PACKAGE])?;
    let apk = apk_path(&location)?;
    let native = format!(
        "{}/lib/arm64/libkvmt.so",
        apk.rsplit_once('/').ok_or_else(invalid)?.0
    );
    for (path, digest) in [
        (apk, &enrolled.apk_sha256),
        (native.as_str(), &enrolled.native_sha256),
    ] {
        let result = shell(&["sha256sum", path])?;
        let fields: Vec<_> = result.split_ascii_whitespace().collect();
        ensure(
            fields.as_slice() == [digest.as_str(), path],
            "installed S21 image digest changed",
        )?;
    }
    let interfaces = shell(&["ip", "-o", "-4", "addr", "show", "dev", "wlan0"])?;
    let found: Vec<_> = interfaces
        .lines()
        .filter_map(|line| line.split_once(" inet "))
        .filter_map(|(_, info)| info.split_once('/'))
        .filter_map(|(ip, _)| ip.parse::<std::net::Ipv4Addr>().ok())
        .collect();
    ensure(
        found == [*expected.endpoint.ip()],
        "S21 Wi-Fi address differs from the registered route",
    )?;
    Ok((enrolled, deadline))
}

fn shell(enrolled: &Enrollment, deadline: Instant, args: &[&str]) -> io::Result<String> {
    read_command(
        enrolled,
        deadline,
        &[["shell", "-T"].as_slice(), args].concat(),
    )
}

fn verify_unlocked(enrolled: &Enrollment, deadline: Instant) -> io::Result<()> {
    let trust = shell(enrolled, deadline, &["dumpsys", "trust"])?;
    let keyguard = shell(enrolled, deadline, &["dumpsys", "window", "policy"])?;
    let power = shell(enrolled, deadline, &["dumpsys", "power"])?;
    let display = shell(enrolled, deadline, &["cmd", "display", "get-displays"])?;
    ensure(
        unlocked(&power, &display, &keyguard, &trust),
        "S21 display or keyguard state is locked or unknown",
    )
}

fn usb_observation(
    enrolled: &Enrollment,
    deadline: Instant,
    run: &str,
    refresh: bool,
) -> io::Result<String> {
    usb_command(
        enrolled,
        deadline,
        if refresh {
            "refresh-readiness"
        } else {
            "status"
        },
        run,
        &[],
    )
}

fn usb_command(
    enrolled: &Enrollment,
    deadline: Instant,
    operation: &'static str,
    run: &str,
    extras: &[&str],
) -> io::Result<String> {
    ensure(
        run.len() == 16 && run.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "S21 USB operation requires the enrolled run identifier",
    )?;
    shell(
        enrolled,
        deadline,
        &[
            "am",
            "broadcast",
            "--receiver-registered-only",
            "-a",
            "lab.kvalah.mt01.USB",
            "-p",
            PACKAGE,
            "--es",
            "op",
            operation,
            "--es",
            "mt013_run",
            run,
        ]
        .into_iter()
        .chain(extras.iter().copied())
        .collect::<Vec<_>>(),
    )
}

/// Prepare an observation through the consent corresponding to this read grant.
/// The handset does not reserve a transfer or bind TCP here.
pub(super) fn prepare_scoped(
    authority: &Directory,
    expected: &fragment::Plan,
    protocol: &str,
    session: &lab::Session,
    scope: &str,
    before_submit: impl FnOnce() -> io::Result<()>,
) -> io::Result<bool> {
    ensure(
        expected.fragment.planned_role() == Some(Role::S21) && pin(scope),
        "S21 prepare requires the exact read grant",
    )?;
    let stage = match &expected.fragment {
        ReadGrant::UiQualification(_) => Prepare::Ui,
        ReadGrant::Campaign(grant) => Prepare::Campaign(grant.cache),
        _ => return Err(invalid()),
    };
    let (enrolled, deadline) = verified_installation(authority, expected, protocol, session)?;
    verify_usb_attachment(&enrolled, deadline)?;
    verify_unlocked(&enrolled, deadline)?;
    let run = expected.fragment.run();
    let at: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis()
        .try_into()
        .map_err(io::Error::other)?;
    let expires = session
        .expires
        .checked_mul(1000)
        .ok_or_else(invalid)?
        .min(at.checked_add(899_000).ok_or_else(invalid)?);
    ensure(expires > at, "S21 qualification consent expired")?;
    submit_preparation(
        stage,
        usb_status(&enrolled, deadline, run)?,
        before_submit,
        || {
            let (operation, cache) = match stage {
                Prepare::Ui => ("prepare-ui", 0),
                Prepare::Campaign(cache) => ("prepare", u16::from(cache)),
            };
            let reply = usb_command(
                &enrolled,
                deadline,
                operation,
                run,
                &[
                    "--es",
                    "mt013_scope",
                    scope,
                    "--ei",
                    "mt013_cache",
                    &cache.to_string(),
                    "--el",
                    "mt013_expires_ms",
                    &expires.to_string(),
                ],
            )?;
            android_control::verify_submission(&reply)
        },
    )
}

#[derive(Clone, Copy)]
enum Prepare {
    Ui,
    Campaign(campaign::Cache),
}

fn submit_preparation(
    stage: Prepare,
    status: Status,
    before_submit: impl FnOnce() -> io::Result<()>,
    submit: impl FnOnce() -> io::Result<()>,
) -> io::Result<bool> {
    match (stage, status) {
        (_, Status::SignedObservation { .. }) => return Ok(false),
        (Prepare::Ui, Status::UiQualificationArmed) | (Prepare::Campaign(_), Status::Armed) => {}
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "S21 has no local consent for this protected read grant",
            ));
        }
    }
    before_submit()?;
    submit()?;
    Ok(true)
}

pub(super) struct PreparedPhone {
    enrolled: Enrollment,
    deadline: Instant,
    run: String,
    observation: Vec<u8>,
}

impl PreparedPhone {
    pub(super) fn verify_observation(&self, readiness: &[u8]) -> io::Result<()> {
        campaign_readiness::match_prepared_phone(readiness, &self.observation)
    }

    pub(super) fn start(
        &self,
        raw: &[u8],
        expected: &UiMobileStart,
        coordinator: &str,
    ) -> io::Result<Instant> {
        let wall = super::full_gate::now_ms()?;
        let checked = campaign_readiness::ui_mobile_start(raw, coordinator, wall)?;
        ensure(
            checked.scope == expected.scope
                && checked.generation == expected.generation
                && checked.read_grant == expected.read_grant,
            "S21 UI start proof does not match the fresh protected scope",
        )?;
        self.submit_start("start-ui", raw, checked.issued_ms, checked.fresh_until_ms)
    }

    pub(super) fn start_campaign(
        &self,
        raw: &[u8],
        expected: &MobileStart,
        coordinator: &str,
    ) -> io::Result<Instant> {
        let checked =
            campaign_readiness::mobile_start(raw, coordinator, super::full_gate::now_ms()?)?;
        ensure(
            checked.scope == expected.scope
                && checked.generation == expected.generation
                && checked.read_grant == expected.read_grant
                && checked.issued_ms == expected.issued_ms
                && checked.fresh_until_ms == expected.fresh_until_ms
                && checked.expires_ms == expected.expires_ms,
            "S21 campaign start proof does not match the fresh protected scope",
        )?;
        self.submit_start("start", raw, checked.issued_ms, checked.fresh_until_ms)
    }

    fn submit_start(
        &self,
        operation: &'static str,
        raw: &[u8],
        issued_ms: u64,
        fresh_until_ms: u64,
    ) -> io::Result<Instant> {
        let now = Instant::now();
        let wall = super::full_gate::now_ms()?;
        let remaining = fresh_until_ms
            .checked_sub(wall)
            .filter(|_| issued_ms <= wall)
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "S21 start proof expired"))?;
        let deadline = self.deadline.min(now + Duration::from_millis(remaining));
        ensure(raw.len() <= 8192, "S21 start proof exceeds its bound")?;
        let token = URL_SAFE_NO_PAD.encode(raw);
        let reply = usb_command(
            &self.enrolled,
            deadline,
            operation,
            &self.run,
            &["--es", "mt013_start_b64", &token],
        )?;
        android_control::verify_submission(&reply)?;
        Ok(deadline)
    }

    pub(super) fn confirm_listener(
        &self,
        deadline: Instant,
        issued_ms: u64,
        fresh_until_ms: u64,
    ) -> io::Result<u64> {
        while Instant::now() < deadline {
            match usb_status(&self.enrolled, deadline, &self.run)? {
                Status::Listening => {
                    let observed = super::full_gate::now_ms()?;
                    current_adb_reply(Instant::now(), deadline)?;
                    if !(issued_ms..=fresh_until_ms).contains(&observed) {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "S21 listener confirmation expired",
                        ));
                    }
                    return Ok(observed);
                }
                Status::SignedObservation { .. } | Status::Busy => {
                    thread::sleep(Duration::from_millis(25));
                }
                _ => break,
            }
        }
        Err(io::Error::other(
            "S21 start submitted without a confirmed listener",
        ))
    }
}

pub(super) fn prepared_readiness(
    authority: &Directory,
    expected: &fragment::Plan,
    protocol: &str,
    session: &lab::Session,
) -> io::Result<PreparedPhone> {
    ensure(
        matches!(
            &expected.fragment,
            ReadGrant::UiQualification(_) | ReadGrant::Campaign(_)
        ) && expected.fragment.planned_role() == Some(Role::S21),
        "S21 start requires the exact protected read grant",
    )?;
    let (enrolled, deadline) = verified_installation(authority, expected, protocol, session)?;
    verify_usb_attachment(&enrolled, deadline)?;
    verify_unlocked(&enrolled, deadline)?;
    let run = expected.fragment.run();
    let Status::SignedObservation { original, .. } = usb_status(&enrolled, deadline, run)? else {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "S21 has no prepared readiness observation for this protected run",
        ));
    };
    Ok(PreparedPhone {
        enrolled,
        deadline,
        run: run.to_owned(),
        observation: original,
    })
}

fn usb_status(enrolled: &Enrollment, deadline: Instant, run: &str) -> io::Result<Status> {
    let reply = usb_observation(enrolled, deadline, run, false)?;
    android_control::status(&reply, &enrolled.peer, Some(run))
}

fn verify_usb_attachment(enrolled: &Enrollment, deadline: Instant) -> io::Result<()> {
    ensure(
        adb_query(enrolled, deadline, &["-d"], &["get-serialno"])?.trim() == enrolled.serial,
        "enrolled S21 has no authorized USB transport",
    )
}

pub(super) fn refresh_observation(
    authority: &Directory,
    expected: &fragment::Plan,
    protocol: &str,
    session: &lab::Session,
) -> io::Result<()> {
    ensure(
        expected.fragment.planned_role() == Some(Role::S21)
            && matches!(
                expected.fragment,
                ReadGrant::Campaign(_) | ReadGrant::UiQualification(_)
            ),
        "S21 refresh requires the current protected read grant",
    )?;
    let (enrolled, deadline) = verified_installation(authority, expected, protocol, session)?;
    verify_usb_attachment(&enrolled, deadline)?;
    verify_unlocked(&enrolled, deadline)?;
    let run = expected.fragment.run();
    ensure(
        matches!(
            usb_status(&enrolled, deadline, run)?,
            Status::SignedObservation { .. }
        ),
        "no pending scoped S21 observation to refresh",
    )?;
    android_control::verify_submission(&usb_observation(&enrolled, deadline, run, true)?)
}

pub(super) fn qualification_status(
    authority: &Directory,
    expected: &fragment::Plan,
    protocol: &str,
    session: &lab::Session,
) -> io::Result<Status> {
    ensure(
        matches!(
            &expected.fragment,
            ReadGrant::UiQualification(_) | ReadGrant::Campaign(_) | ReadGrant::Qualification(_)
        ) && expected.fragment.planned_role() == Some(Role::S21),
        "phone status requires the registered qualification read grant for S21",
    )?;
    let (enrolled, deadline) = verified_installation(authority, expected, protocol, session)?;
    verify_usb_attachment(&enrolled, deadline)?;
    verify_unlocked(&enrolled, deadline)?;
    usb_status(&enrolled, deadline, expected.fragment.run())
}

pub(super) fn qualify_cache(
    authority: &Directory,
    expected: &fragment::Plan,
    protocol: &str,
    session: &lab::Session,
    before_submit: impl FnOnce() -> io::Result<()>,
) -> io::Result<bool> {
    ensure(
        matches!(&expected.fragment, ReadGrant::Qualification(_))
            && expected.fragment.planned_role() == Some(Role::S21),
        "cache qualification needs the registered S21 read grant",
    )?;
    let (enrolled, deadline) = verified_installation(authority, expected, protocol, session)?;
    verify_usb_attachment(&enrolled, deadline)?;
    verify_unlocked(&enrolled, deadline)?;
    let run = expected.fragment.run();
    submit_cache_slot(usb_status(&enrolled, deadline, run)?, before_submit, || {
        let reply = usb_command(&enrolled, deadline, "qualify-cache", run, &[])?;
        android_control::verify_submission(&reply)
    })
}

fn submit_cache_slot(
    status: Status,
    before_submit: impl FnOnce() -> io::Result<()>,
    submit: impl FnOnce() -> io::Result<()>,
) -> io::Result<bool> {
    match status {
        Status::Listening | Status::SavedOutcome { .. } => return Ok(false),
        Status::QualificationArmed => {}
        Status::LocalConsentRequired => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "S21 requires local consent for one cache qualification",
            ));
        }
        _ => {
            return Err(io::Error::other(
                "S21 has no available cache qualification slot",
            ));
        }
    }
    before_submit()?;
    submit()?;
    Ok(true)
}

pub(super) fn observe(
    authority: &Directory,
    expected: &fragment::Plan,
    route: &str,
    protocol: &str,
    session: &lab::Session,
) -> io::Result<()> {
    let (enrolled, deadline) = verified_installation(authority, expected, protocol, session)?;
    let shell = |args: &[&str]| shell(&enrolled, deadline, args);
    let service = shell(&["dumpsys", "activity", "services", PACKAGE])?;
    let native_pid = shell(&["pidof", "libkvmt.so"])?
        .trim()
        .parse::<u32>()
        .map_err(|_| invalid())?;
    let app_pid = shell(&["pidof", PACKAGE])?
        .trim()
        .parse::<u32>()
        .map_err(|_| invalid())?;
    let processes = shell(&["ps", "-A", "-o", "PID,PPID,NAME"])?;
    ensure(
        native_pid > 0
            && app_pid > 0
            && native_pid != app_pid
            && service
                .lines()
                .any(|line| line.contains("ServiceRecord{") && line.contains("Lab$SessionService"))
            && processes.lines().any(|line| {
                let fields: Vec<_> = line.split_ascii_whitespace().collect();
                fields.len() == 3
                    && fields[0].parse() == Ok(native_pid)
                    && fields[1].parse() == Ok(app_pid)
                    && fields[2].ends_with("libkvmt.so")
            }),
        "S21 authorized service or native child not observed",
    )?;
    verify_unlocked(&enrolled, deadline)?;
    if matches!(
        &expected.fragment,
        ReadGrant::UiQualification(_) | ReadGrant::Campaign(_) | ReadGrant::Qualification(_)
    ) {
        verify_usb_attachment(&enrolled, deadline)?;
        ensure(
            matches!(
                usb_status(&enrolled, deadline, expected.fragment.run())?,
                Status::Listening
            ),
            "S21 has no confirmed listener for this protected run",
        )?;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    ensure(
        session.issued <= now && now < session.expires,
        "S21 observation outside current consent",
    )?;
    eprintln!(
        "{}",
        json!({
            "s21_management_observation": true, "role": Role::S21, "source": "authorized_adb",
            "generation": session.generation.to_string(), "consent": session.receipt,
            "observed_at": now, "route": route, "peer": enrolled.peer, "protocol": protocol,
            "apk_sha256": enrolled.apk_sha256, "native_sha256": enrolled.native_sha256,
            "display": "on", "keyguard": "unlocked", "native_pid": native_pid,
            "app_pid": app_pid,
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const PRIMARY: &str = concat!(
        "  Display id 0: DisplayInfo{\"Built-in Screen\", displayId 0, ",
        "state ON, committedState ON, type INTERNAL}, DisplayMetrics{}, isValid=true\n"
    );

    #[test]
    fn an_adb_reply_observed_at_or_after_the_deadline_is_stale() -> io::Result<()> {
        let first = Instant::now();
        let deadline = first + Duration::from_millis(5);
        current_adb_reply(first, deadline)?;
        current_adb_reply(deadline - Duration::from_nanos(1), deadline)?;
        for at in [deadline, deadline + Duration::from_nanos(1)] {
            assert_eq!(
                current_adb_reply(at, deadline).unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
        }
        Ok(())
    }

    #[test]
    fn campaign_preparation_needs_series_consent_and_claims_before_submission() -> io::Result<()> {
        let calls = Cell::new(0);
        let claim = || {
            calls.set(calls.get() + 1);
            Ok(())
        };
        let send = || {
            assert_eq!(calls.get(), 1);
            calls.set(2);
            Ok(())
        };
        let campaign = Prepare::Campaign(campaign::Cache::Verified);
        for state in [
            Status::Busy,
            Status::Checking,
            Status::QualificationArmed,
            Status::UiQualificationArmed,
            Status::Listening,
            Status::LocalConsentRequired,
        ] {
            assert!(submit_preparation(campaign, state, claim, send).is_err());
        }
        assert!(!submit_preparation(
            campaign,
            Status::SignedObservation {
                observation: Value::Null,
                original: Vec::new(),
            },
            claim,
            send,
        )?);
        assert!(submit_preparation(Prepare::Ui, Status::Armed, claim, send).is_err());
        assert!(
            submit_preparation(
                campaign,
                Status::Armed,
                || Err(io::Error::other("revoked before claim")),
                send,
            )
            .is_err()
        );
        assert_eq!(calls.get(), 0);
        assert!(submit_preparation(campaign, Status::Armed, claim, send)?);
        assert_eq!(calls.get(), 2);
        Ok(())
    }

    #[test]
    fn cache_slot_never_dispatches_without_consent_or_when_a_previous_submission_exists()
    -> io::Result<()> {
        let claims = Cell::new(0);
        let sent = Cell::new(0);
        let claim = || {
            claims.set(claims.get() + 1);
            Ok(())
        };
        let submit = || {
            sent.set(sent.get() + 1);
            Ok(())
        };
        assert!(submit_cache_slot(Status::LocalConsentRequired, claim, submit).is_err());
        assert!(submit_cache_slot(Status::UiQualificationArmed, claim, submit).is_err());
        assert!(submit_cache_slot(Status::Armed, claim, submit).is_err());
        assert!(submit_cache_slot(Status::Busy, claim, submit).is_err());
        assert!(!submit_cache_slot(Status::Listening, claim, submit)?);
        let saved = Status::SavedOutcome {
            outcome: serde_json::Value::Null,
            original: Vec::new(),
        };
        assert!(!submit_cache_slot(saved, claim, submit)?);
        assert_eq!((claims.get(), sent.get()), (0, 0));
        assert!(
            submit_cache_slot(
                Status::QualificationArmed,
                || Err(io::Error::other("generation already claimed")),
                submit,
            )
            .is_err()
        );
        assert_eq!(sent.get(), 0);
        assert!(submit_cache_slot(
            Status::QualificationArmed,
            claim,
            submit
        )?);
        assert_eq!((claims.get(), sent.get()), (1, 1));
        Ok(())
    }

    #[test]
    fn screen_on_does_not_establish_keyguard_state() {
        let power = "  mWakefulness=Awake\n";
        let current = "User 0 (current): trusted=0, deviceLocked=0, strongAuthRequired=0\n";
        assert!(unlocked(power, PRIMARY, "   showing=false\n", current));
        assert!(!unlocked(power, PRIMARY, "", current));
        assert!(!unlocked(power, PRIMARY, "   showing=true\n", current));
        assert!(!unlocked(power, PRIMARY, "   showing=false\n", ""));
        assert!(!unlocked(
            power,
            PRIMARY,
            "showing=false\nshowing=true\n",
            current
        ));
        assert!(!unlocked(
            power,
            "committedState ON\n",
            "showing=false\n",
            current
        ));
    }

    #[test]
    fn requires_one_valid_internal_default_display_with_both_states_on() {
        let secondary = PRIMARY
            .replace("Display id 0", "Display id 1")
            .replace("displayId 0", "displayId 1")
            .replace("type INTERNAL", "type EXTERNAL");
        assert!(default_display_on(&format!("{secondary}{PRIMARY}")));
        assert!(!default_display_on(&secondary));
        assert!(!default_display_on(&format!("{PRIMARY}{PRIMARY}")));
        assert!(!default_display_on(
            &PRIMARY.replace("displayId 0", "displayId 1")
        ));
        assert!(!default_display_on(
            &PRIMARY.replace("type INTERNAL", "type EXTERNAL")
        ));
        assert!(!default_display_on(
            &PRIMARY.replace("state ON,", "state DOZE,")
        ));
        assert!(!default_display_on(
            &PRIMARY.replace("committedState ON", "committedState OFF")
        ));
        assert!(!default_display_on(
            &PRIMARY.replace("committedState ON, ", "")
        ));
        assert!(!default_display_on(
            &PRIMARY.replace("state ON,", "state OFF, state ON,")
        ));
        assert!(!default_display_on(
            &PRIMARY.replace("isValid=true", "isValid=false")
        ));
    }
}
