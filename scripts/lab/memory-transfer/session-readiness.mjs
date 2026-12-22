// Current measurements belong to a single local grant. Static evidence has no grant data.
import {createHash, verify, X509Certificate} from "node:crypto";

const sha = bytes => createHash("sha256").update(bytes).digest("hex");
const digest = value => typeof value === "string" && /^[0-9a-f]{64}$/.test(value);
const count = value => Number.isSafeInteger(value) && value >= 0;
const check = (ok, message) => { if (!ok) throw Error(message); };
const domain = Buffer.from("KVALAH/MT01/current-readiness/1\0");
export const peerRoles = ["rog", "mac", "s21"];
export const generation = value => typeof value === "string" && /^[1-9][0-9]{0,19}$/.test(value) &&
  BigInt(value) <= 18446744073709551615n;

export function sessionScope(grant, run) {
  return sha(JSON.stringify([
    grant.generation, grant.profile, grant.identity, grant.consent_sha256, grant.config, grant.route,
    grant.issued, grant.expires, grant.action, grant.rows, grant.input, grant.desktop, grant.limits,
    run.commit, run.tree, run.helper,
  ]));
}

export function checkCurrentSession(payload, grant, run, build, now) {
  check(generation(grant.generation) && [grant.profile, grant.identity, grant.consent_sha256,
    grant.config, grant.route, grant.input, grant.desktop, grant.limits].every(digest),
  "grant bindings");
  check(count(grant.issued) && count(grant.expires) && grant.expires - grant.issued <= 1500 &&
    grant.issued * 1000 <= now && now < grant.expires * 1000, "grant window");
  check(payload?.schema === 1 && Array.isArray(payload.observations) &&
    payload.observations.length === peerRoles.length + 1, "current observations");
  const scope = sessionScope(grant, run);
  const pins = {...run.partnerPins, msi: grant.identity};
  const binaries = {...build.peer_binaries, msi: grant.desktop};
  check(peerRoles.every(role => count(run.peerBudgets?.[role]) &&
    run.peerBudgets[role] > 0 && digest(run.peerReadGrants?.[role])), "planned peer grants");
  const total = peerRoles.reduce((sum, role) => sum + run.peerBudgets[role], 0);
  check(count(total), "planned host traffic");
  const plannedBytes = {...run.peerBudgets, msi: total};
  const remaining = new Set(["msi", ...peerRoles]);
  for (const record of payload.observations) {
    const leaf = decode(record.leaf, 2048);
    const message = decode(record.payload, 4096);
    const signature = decode(record.signature, 72);
    const row = JSON.parse(message);
    check(remaining.delete(row.role) && row.scope === scope && sha(leaf) === pins[row.role] &&
      row.binary === binaries[row.role] && digest(row.binary), "observation binding");
    const cert = new X509Certificate(leaf);
    const key = cert.publicKey;
    check(cert.raw.equals(leaf) && key.asymmetricKeyType === "ec" &&
      key.asymmetricKeyDetails.namedCurve === "prime256v1" &&
      verify("sha256", Buffer.concat([domain, message]), key, signature), "observation signature");
    // The protocol samples mobile state every five seconds. Older snapshots
    // cannot establish current device availability before a new admission.
    check(count(row.observed_ms) && count(row.expires_ms) && row.observed_ms >= grant.issued * 1000 &&
      row.observed_ms <= now && now - row.observed_ms <= 5000 && row.expires_ms > now &&
      row.expires_ms <= grant.expires * 1000 &&
      row.resource_holder === null && count(row.remaining_bytes) &&
      generation(row.generation), "stale or busy device");
    const planned = plannedBytes[row.role];
    check(row.planned_bytes === planned && row.remaining_bytes >= planned, "current device quota");
    if (row.role === "msi") {
      check(row.generation === grant.generation && row.debt_percent_ms === 0 &&
        row.read_grant == null, "host generation or compute debt");
    } else {
      check(row.debt_percent_ms == null && row.read_grant === run.peerReadGrants[row.role],
        "current peer read grant");
    }
  }
}

function decode(value, max) {
  check(typeof value === "string" && value.length <= 4 * Math.ceil(max / 3), "signed observation size");
  const bytes = Buffer.from(value, "base64");
  check(bytes.length > 0 && bytes.length <= max && bytes.toString("base64") === value, "signed observation encoding");
  return bytes;
}
