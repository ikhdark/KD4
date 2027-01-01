'use strict';

// Adapter for the npm that the plugin loader already uses. Load configuration
// and pacote from that installation, not from the workspace or global NODE_PATH.
const { createWriteStream } = require('node:fs');
const fs = require('node:fs/promises');
const { createRequire } = require('node:module');
const path = require('node:path');
const { Transform } = require('node:stream');
const { pipeline } = require('node:stream/promises');

const [npmCli, destination, maxBytesText, packageSpec, registry] = process.argv.slice(2);
const maxBytes = Number(maxBytesText);

const STALL_MS = 60_000;

async function acquire(stop) {
  if (!Number.isSafeInteger(maxBytes) || maxBytes <= 0) {
    throw new Error('Invalid acquisition byte limit');
  }
  const npmRoot = path.dirname(path.dirname(npmCli));
  const npmRequire = createRequire(npmCli);
  const Config = npmRequire('@npmcli/config');
  const { definitions, flatten, shorthands, nerfDarts } =
    npmRequire('@npmcli/config/lib/definitions');
  const pacote = npmRequire('pacote');
  const Arborist = npmRequire('@npmcli/arborist');
  const spec = npmRequire('npm-package-arg')(packageSpec);
  // Marketplace npm sources are registry packages, not directories, arbitrary
  // URLs, aliases, or git specs that could have different preparation semantics.
  if (!spec.registry || !['tag', 'range', 'version'].includes(spec.type)) {
    throw new Error('Expected a registry package');
  }

  const argv = [process.execPath, npmCli, 'pack', '--ignore-scripts'];
  if (registry !== undefined) {
    argv.push('--registry', registry);
  }
  argv.push('--', packageSpec);
  const config = new Config({
    npmPath: npmRoot, argv, definitions, flatten, shorthands, nerfDarts, warn: false,
  });
  await config.load();
  // Registry routing/auth, proxies, TLS, offline mode and release policy are
  // evaluated by the npm installation's own config and fetch libraries.
  const cancel = new AbortController();
  const stalled = Object.assign(new Error('Package download stalled'), { code: 'CODEX_NPM_STALLED' });
  const stall = setTimeout(() => { stop(stalled); cancel.abort(); }, STALL_MS);
  const options = {
    ...config.flat, Arborist, preferOnline: true, ignoreScripts: true, signal: cancel.signal,
  };
  if (options.minReleaseAgeExclude?.length) {
    const {
      isReleaseAgeExcluded, trustedSpecName,
    } = npmRequire('@npmcli/arborist/lib/release-age-exclude.js');
    if (isReleaseAgeExcluded(trustedSpecName(spec), options.minReleaseAgeExclude)) {
      options.before = null;
    }
  }
  const manifest = await pacote.manifest(spec, { ...options, _isRoot: true });
  stall.refresh();
  if (!manifest._id || !manifest._resolved) {
    throw new Error('Registry did not resolve the package archive');
  }

  const tooLarge = Object.assign(new Error('Package archive too large'), { code: 'CODEX_NPM_SIZE_LIMIT' });
  let attempt = 0;
  await pacote.tarball.stream(manifest._resolved, async (stream) => {
    // A retry has a fresh, private output. Pipeline waits for close and tracks
    // read errors, including npm's checksum errors during the writer's flush.
    const partial = `${destination}.part-${++attempt}`;
    let remaining = maxBytes;
    let oversized = false;
    const limit = new Transform({
      transform(chunk, encoding, done) {
        if (chunk.length > remaining) {
          oversized = true;
          done(tooLarge);
          return;
        }
        remaining -= chunk.length;
        stall.refresh();
        done(null, chunk);
      },
    });
    try {
      await pipeline(stream, limit, createWriteStream(partial, { flags: 'wx' }));
      await fs.rename(partial, destination);
    } catch (error) {
      if (oversized) {
        cancel.abort(); // pacote forwards this to the registry request.
      }
      // The caller also owns the containing temporary directory on failure.
      await fs.rm(partial, { force: true }).catch(() => {});
      throw oversized ? tooLarge : error;
    }
  }, { ...options, integrity: manifest._integrity });
  clearTimeout(stall);
}

// The stall ends the wait even if npm does not forward the cancellation.
new Promise((done, stop) => { acquire(stop).then(done, stop); }).catch((error) => {
  // Do not print registry URLs, credentials or server-controlled messages.
  if (error?.code === 'CODEX_NPM_SIZE_LIMIT') {
    console.error(`npm package archive exceeds maximum size of ${maxBytes} bytes`);
  } else if (error?.code === 'CODEX_NPM_STALLED') {
    console.error(`npm package download stopped: no data for ${STALL_MS / 1000} seconds`);
  } else if (error?.code === 'MODULE_NOT_FOUND' || error?.code === 'ERR_PACKAGE_PATH_NOT_EXPORTED') {
    console.error('The selected npm installation does not provide the npm streaming dependencies');
  } else {
    const code = typeof error?.code === 'string' && /^[A-Z0-9_]{1,40}$/.test(error.code)
      ? ` (${error.code})` : '';
    console.error(`npm package acquisition failed${code}`);
  }
  process.exitCode = 1;
  // Leave time to flush the message, but do not wait for a request that hangs.
  setTimeout(() => process.exit(), 500).unref();
});
