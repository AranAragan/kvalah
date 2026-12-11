const historicalElectron = /^v0\.[0-9]\.(?:0|[1-9]\d*)(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/;
const computeOrFusion = /^v(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)-(?:compute|fusion)(?:\.[0-9A-Za-z-]+)+$/;

export function electronReleaseVersion(tag) {
  if (typeof tag !== 'string' || (!historicalElectron.test(tag) && !computeOrFusion.test(tag))) {
    throw new Error('Tag is outside the Electron release channel. Use the separately reviewed Rust Workspace distribution process for native releases.');
  }
  return tag.slice(1);
}
