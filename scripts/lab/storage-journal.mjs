import fs from 'node:fs/promises';
import path from 'node:path';
import { randomUUID } from 'node:crypto';

const JOURNAL_BYTES = 2 * 1024 * 1024;

export function rollingJournal(entries, sequence) {
  const pages = [];
  let epoch;
  let after = 0;
  let gap = false;
  let invalidEpoch = false;
  let bytes = 0;

  function record(page) {
    const length = Buffer.byteLength(JSON.stringify(page));
    if (pages.length >= 1024 || bytes + length > JOURNAL_BYTES) return false;
    pages.push(page);
    bytes += length;
    return true;
  }

  async function collect(fetch, deadline) {
    let latest;
    const result = reason => ({ pages:[...pages], complete: reason === null, reason });
    if (invalidEpoch) return result('journal_epoch_changed');
    for (let pageCount = 0; pageCount < 128; pageCount++) {
      const remaining = Math.floor(deadline - performance.now());
      if (remaining <= 0) return result('capture_deadline');
      let page;
      try {
        page = await fetch(epoch, after, remaining);
      } catch (error) {
        return result(error.message);
      }
      if (!page) return result('journal_unavailable');
      if (epoch !== undefined && page.epoch !== epoch) {
        invalidEpoch = true;
        return result('journal_epoch_changed');
      }
      epoch = page.epoch;
      latest ??= page.latest;
      if (page.gap) {
        if (page.oldest <= after + 1) return result('journal_gap_without_progress');
        if (!record(page)) return result('capture_size_limit');
        gap = true;
        after = page.oldest - 1;
        continue;
      }
      const rows = page[entries];
      if (rows.length > 0) {
        let expected = after + 1;
        for (const row of rows) {
          if (row[sequence] !== expected) return result('journal_sequence_gap');
          expected++;
        }
        if (!record(page)) return result('capture_size_limit');
        after = rows.at(-1)[sequence];
      }
      if (after >= latest) return result(gap ? 'journal_prefix_or_gap_evicted' : null);
      if (rows.length === 0) return result('journal_stopped_progressing');
    }
    return result('snapshot_page_limit');
  }

  return { collect };
}

// Commit a private evidence file without overwriting the last complete
// checkpoint in-place. Files remaining after observer loss are readable.
export async function persistEvidence(file, value) {
  const bytes = JSON.stringify(value) + '\n';
  const temporary = file + '.' + randomUUID() + '.tmp';
  try {
    const handle = await fs.open(temporary, 'wx', 0o600);
    try {
      await handle.writeFile(bytes);
      await handle.sync();
    } finally {
      await handle.close();
    }
    await fs.rename(temporary, file);
    if (process.platform !== 'win32') {
      const directory = await fs.open(path.dirname(file), 'r');
      try { await directory.sync(); }
      finally { await directory.close(); }
    }
  } finally {
    await fs.rm(temporary, { force: true });
  }
}
