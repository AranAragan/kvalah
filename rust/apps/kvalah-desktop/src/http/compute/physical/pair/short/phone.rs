//! Read-only management observations from the already-authorized Android device.
use super::*;
use std::net::{SocketAddrV4, TcpStream};

const PACKAGE: &str = "lab.kvalah.mt01";
const MAX_OUTPUT: u64 = 256 * 1024;
// The display service includes OEM history unrelated to display power. Keep all
// controller headers and fields used by the parser, including conflicting ones.
const DISPLAY_POWER_QUERY: &str = concat!(
    "set -o pipefail; dumpsys display | grep -E ",
    "'Display Power Controller:|^[[:space:]]*m(DisplayId|ScreenState)='"
);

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
        .split("Display Power Controller:")
        .skip(1)
        .filter(|controller| {
            let mut ids = controller
                .lines()
                .filter_map(|line| line.trim().strip_prefix("mDisplayId="))
                .map(str::trim)
                .peekable();
            ids.peek().is_some() && ids.all(|id| id == "0")
        });
    let Some(controller) = defaults.next() else {
        return false;
    };
    let mut states = controller
        .lines()
        .filter_map(|line| line.trim().strip_prefix("mScreenState="))
        .map(str::trim)
        .peekable();
    defaults.next().is_none() && states.peek().is_some() && states.all(|state| state == "ON")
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
    ensure(
        Instant::now() < deadline,
        "S21 management observation expired",
    )?;
    let mut cmd = Command::new(&enrolled.adb);
    cmd.args(["-H", "127.0.0.1", "-P", "5037", "-s", &enrolled.serial])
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
                child.drain_after_exit(Duration::from_millis(500))?;
                return ensure(status.success(), "S21 management query refused");
            }
            if Instant::now() >= deadline {
                child.terminate()?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "S21 management deadline",
                ));
            }
            thread::sleep(Duration::from_millis(20));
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
    String::from_utf8(body).map_err(io::Error::other)
}

pub(super) fn observe(
    authority: &Directory,
    expected: &fragment::Plan,
    route: &str,
    protocol: &str,
    session: &lab::Session,
) -> io::Result<()> {
    let raw = authority
        .read("mt012-s21-enrollment.json", 4096)
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::other("registered S21 management binding is absent from host authority")
        })?;
    let enrolled: Enrollment = serde_json::from_slice(&raw)?;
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
    let trust = shell(&["dumpsys", "trust"])?;
    let keyguard = shell(&["dumpsys", "window", "policy"])?;
    let power = shell(&["dumpsys", "power"])?;
    let display = shell(&[DISPLAY_POWER_QUERY])?;
    ensure(
        unlocked(&power, &display, &keyguard, &trust),
        "S21 display or keyguard state is locked or unknown",
    )?;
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

    #[test]
    fn screen_on_does_not_establish_keyguard_state() {
        let power = "  mWakefulness=Awake\n";
        let phone = "Display Power Controller:\n  mDisplayId=0\n  mScreenState=ON\n";
        let current = "User 0 (current): trusted=0, deviceLocked=0, strongAuthRequired=0\n";
        assert!(unlocked(power, phone, "   showing=false\n", current));
        assert!(!unlocked(power, phone, "", current));
        assert!(!unlocked(power, phone, "   showing=true\n", current));
        assert!(!unlocked(power, phone, "   showing=false\n", ""));
        assert!(!unlocked(
            power,
            phone,
            "showing=false\nshowing=true\n",
            current
        ));
        assert!(!unlocked(
            power,
            "mCommittedState=ON\n",
            "showing=false\n",
            current
        ));
        assert!(!unlocked(
            power,
            &phone.replace("mDisplayId=0", "mDisplayId=1"),
            "showing=false\n",
            current
        ));
        assert!(!unlocked(
            power,
            &phone.replace("ON", "DOZE"),
            "showing=false\n",
            current
        ));
    }

    #[test]
    fn compact_display_observation_keeps_controller_boundaries() {
        let primary = "Display Power Controller:\n  mDisplayId=0\n   mScreenState=ON\n";
        let secondary = "Display Power Controller:\n  mDisplayId=1\n   mScreenState=OFF\n";
        assert!(default_display_on(&format!("{primary}{secondary}")));
        assert!(!default_display_on(&format!(
            "{secondary}{primary}{primary}"
        )));
        assert!(!default_display_on(&format!(
            "{primary}   mScreenState=DOZE\n{secondary}"
        )));
        assert!(!default_display_on(&format!(
            "{secondary}   mScreenState=ON\n"
        )));
    }
}
