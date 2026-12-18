// Stand configuration check. It grants nothing, starts no model, opens no
// product connection and debits no quota. The result is readiness, not a physical PASS.
import {readFileSync} from "node:fs";
import {checkConfiguration} from "./short-transition.mjs";

const bytes = readFileSync(process.argv[2]);
if (bytes.length > 65536) throw Error("config manifest bound");
const report = checkConfiguration(JSON.parse(bytes.toString("utf8")));
process.stdout.write(JSON.stringify(report) + "\n");
process.exitCode = report.missing.length === 0 ? 0 : 3;
