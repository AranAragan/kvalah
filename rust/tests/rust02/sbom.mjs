// Validate the generated SBOM against the official CycloneDX 1.6 JSON schemas
// supplied in the first argument. No schema resolution over the network.
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { createHash } from 'node:crypto';
import { createRequire } from 'node:module';

const [schemaDir, bomFile] = process.argv.slice(2);
if (!schemaDir || !bomFile) throw new Error('usage: node sbom.mjs <schema-directory> <sbom.cdx.json>');
const require = createRequire(new URL('../../../offload/package.json', import.meta.url));
const Ajv = require('ajv');
const ajv = new Ajv({ strict: false, allErrors: true, logger: false });
require('ajv-formats')(ajv);
const read = file => {
  const bytes = readFileSync(file);
  return { doc: JSON.parse(bytes), sha256: createHash('sha256').update(bytes).digest('hex') };
};
const schemas = {};
for (const name of ['spdx.schema.json','jsf-0.82.schema.json','bom-1.6.schema.json']) {
  const {doc, sha256} = read(join(schemaDir,name));
  schemas[name] = sha256;
  ajv.addSchema(doc);
}
const bom = read(bomFile);
const validate = ajv.getSchema('http://cyclonedx.org/schema/bom-1.6.schema.json');
const valid = validate(bom.doc);
console.log(JSON.stringify({status:valid?'PASS':'FAIL',validator:'ajv '+require('ajv/package.json').version,
  schema_source:'https://cyclonedx.org/schema/',schema_sha256:schemas,sbom_sha256:bom.sha256,
  components:bom.doc.components?.length,errors:validate.errors}));
if (!valid) process.exitCode=1;
