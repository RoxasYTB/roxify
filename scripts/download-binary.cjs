'use strict';
/**
 * Prebuilt-binary downloader used by postinstall.
 *
 * Security properties (see PR description):
 *  - The downloaded release is pinned to this package's version. It never
 *    silently upgrades to "latest", which could pair a JS package with an
 *    incompatible (or unexpected) native binary. ROXIFY_BINARY_VERSION is an
 *    explicit opt-in override.
 *  - When the release publishes `<asset>.sha256`, the download is verified
 *    against it and rejected on mismatch. Set ROXIFY_REQUIRE_CHECKSUM=1 to
 *    refuse assets without a published checksum (older releases).
 *  - Redirects are followed only over HTTPS to github.com /
 *    *.githubusercontent.com (GitHub release asset hosts).
 *  - Downloads are size-capped, written to a temp file in the destination
 *    directory, fsynced and atomically renamed, so an interrupted install
 *    never leaves a truncated binary that later runs would trust.
 */
const https = require('https');
const { createHash, randomBytes } = require('crypto');
const {
    existsSync, mkdirSync, chmodSync, unlinkSync, renameSync, openSync,
    writeSync, fsyncSync, closeSync,
} = require('fs');
const { join, dirname } = require('path');
const { platform, arch } = require('os');

const GITHUB_REPO = 'RoxasYTB/roxify';
const DIST_DIR = join(__dirname, '..', 'dist');
const root = join(__dirname, '..');
// Native binaries are a few MB; 512 MiB is a generous hard cap.
const MAX_BINARY_BYTES = 512 * 1024 * 1024;
const MAX_CHECKSUM_BYTES = 4096;
const VERSION_RE = /^[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?$/;

function getPlatformBinary() {
    const map = {
        linux: { x64: 'roxify_native', arm64: 'roxify_native' },
        win32: { x64: 'roxify_native.exe', arm64: 'roxify_native.exe' },
        darwin: { x64: 'rox-macos-universal', arm64: 'rox-macos-universal' },
    };
    const osMap = map[platform()];
    return (osMap && osMap[arch()]) || null;
}

function getReleaseAssetName() {
    const map = {
        linux: {
            x64: 'roxify_native-x86_64-unknown-linux-gnu',
            arm64: 'roxify_native-aarch64-unknown-linux-gnu',
        },
        win32: {
            x64: 'roxify_native-x86_64-pc-windows-msvc.exe',
            arm64: 'roxify_native-aarch64-pc-windows-msvc.exe',
        },
        darwin: { x64: 'rox-macos-universal', arm64: 'rox-macos-universal' },
    };
    const osMap = map[platform()];
    return (osMap && osMap[arch()]) || null;
}

function getNativeLibAssetName() {
    const triples = {
        linux: { x64: 'x86_64-unknown-linux-gnu', arm64: 'aarch64-unknown-linux-gnu' },
        win32: { x64: 'x86_64-pc-windows-msvc', arm64: 'aarch64-pc-windows-msvc' },
        darwin: { x64: 'x86_64-apple-darwin', arm64: 'aarch64-apple-darwin' },
    };
    const osMap = triples[platform()];
    const triple = osMap && osMap[arch()];
    return triple ? `roxify_native-${triple}.node` : null;
}

/** Version whose release assets may be downloaded. Never "latest". */
function resolveVersion(env = process.env) {
    const override = (env.ROXIFY_BINARY_VERSION || '').trim().replace(/^v/, '');
    if (override) {
        if (!VERSION_RE.test(override)) {
            throw new Error(`Invalid ROXIFY_BINARY_VERSION: ${override}`);
        }
        return override;
    }
    const version = require('../package.json').version;
    if (!VERSION_RE.test(version)) {
        throw new Error(`Invalid package version: ${version}`);
    }
    return version;
}

function isAllowedDownloadUrl(url) {
    let parsed;
    try {
        parsed = new URL(url);
    } catch {
        return false;
    }
    if (parsed.protocol !== 'https:') return false;
    const host = parsed.hostname.toLowerCase();
    return host === 'github.com'
        || host === 'api.github.com'
        || host.endsWith('.githubusercontent.com');
}

/** Parse a sha256sum-style file ("<hex>  <name>") or a bare hex digest. */
function parseChecksum(text) {
    const match = String(text).match(/\b([0-9a-fA-F]{64})\b/);
    return match ? match[1].toLowerCase() : null;
}

/**
 * GET `url` into memory with a hard size cap. Resolves null on HTTP 404
 * when `allow404` is set (used for optional checksum assets).
 */
function fetchBuffer(url, { maxBytes, allow404 = false, maxRedirects = 5 } = {}) {
    return new Promise((resolve, reject) => {
        if (!isAllowedDownloadUrl(url)) {
            reject(new Error(`Refusing non-GitHub or non-HTTPS URL: ${url}`));
            return;
        }
        if (maxRedirects < 0) {
            reject(new Error('Too many redirects'));
            return;
        }
        const request = https.get(url, {
            timeout: 60000,
            headers: { 'User-Agent': 'roxify-install' },
        }, (response) => {
            const status = response.statusCode || 0;
            if ([301, 302, 303, 307, 308].includes(status)) {
                const location = response.headers.location;
                response.resume();
                if (!location) {
                    reject(new Error(`HTTP ${status} without Location for ${url}`));
                    return;
                }
                const next = new URL(location, url).toString();
                fetchBuffer(next, { maxBytes, allow404, maxRedirects: maxRedirects - 1 })
                    .then(resolve, reject);
                return;
            }
            if (status === 404 && allow404) {
                response.resume();
                resolve(null);
                return;
            }
            if (status !== 200) {
                response.resume();
                reject(new Error(`HTTP ${status} for ${url}`));
                return;
            }
            const declared = Number(response.headers['content-length']);
            if (Number.isFinite(declared) && declared > maxBytes) {
                response.destroy();
                reject(new Error(`Download too large: ${declared} > ${maxBytes} bytes (${url})`));
                return;
            }
            const chunks = [];
            let received = 0;
            response.on('data', (chunk) => {
                received += chunk.length;
                if (received > maxBytes) {
                    response.destroy();
                    reject(new Error(`Download exceeded ${maxBytes} bytes (${url})`));
                    return;
                }
                chunks.push(chunk);
            });
            response.on('end', () => resolve(Buffer.concat(chunks)));
            response.on('error', reject);
        });
        request.on('error', reject);
        request.on('timeout', () => {
            request.destroy();
            reject(new Error('Request timeout'));
        });
    });
}

/**
 * Download `url` to `dest` atomically (temp file + fsync + rename),
 * streaming so memory stays flat, verifying `expectedSha256` when given.
 * Returns { bytes, sha256 }.
 */
function downloadFile(url, dest, { maxBytes = MAX_BINARY_BYTES, expectedSha256 = null, maxRedirects = 5 } = {}) {
    return new Promise((resolve, reject) => {
        if (!isAllowedDownloadUrl(url)) {
            reject(new Error(`Refusing non-GitHub or non-HTTPS URL: ${url}`));
            return;
        }
        if (maxRedirects < 0) {
            reject(new Error('Too many redirects'));
            return;
        }
        const request = https.get(url, {
            timeout: 60000,
            headers: { 'User-Agent': 'roxify-install' },
        }, (response) => {
            const status = response.statusCode || 0;
            if ([301, 302, 303, 307, 308].includes(status)) {
                const location = response.headers.location;
                response.resume();
                if (!location) {
                    reject(new Error(`HTTP ${status} without Location for ${url}`));
                    return;
                }
                const next = new URL(location, url).toString();
                downloadFile(next, dest, { maxBytes, expectedSha256, maxRedirects: maxRedirects - 1 })
                    .then(resolve, reject);
                return;
            }
            if (status !== 200) {
                response.resume();
                reject(new Error(`HTTP ${status} for ${url}`));
                return;
            }
            const declared = Number(response.headers['content-length']);
            if (Number.isFinite(declared) && declared > maxBytes) {
                response.destroy();
                reject(new Error(`Download too large: ${declared} > ${maxBytes} bytes (${url})`));
                return;
            }
            mkdirSync(dirname(dest), { recursive: true });
            const tmp = `${dest}.part-${process.pid}-${randomBytes(6).toString('hex')}`;
            const hash = createHash('sha256');
            let fd;
            let received = 0;
            let settled = false;
            const fail = (e) => {
                if (settled) return;
                settled = true;
                if (fd !== undefined) {
                    try { closeSync(fd); } catch { /* already closed */ }
                }
                try { unlinkSync(tmp); } catch { /* nothing to clean */ }
                reject(e);
            };
            try {
                fd = openSync(tmp, 'wx', 0o600);
            } catch (e) {
                fail(e);
                return;
            }
            response.on('data', (chunk) => {
                received += chunk.length;
                if (received > maxBytes) {
                    response.destroy();
                    fail(new Error(`Download exceeded ${maxBytes} bytes (${url})`));
                    return;
                }
                hash.update(chunk);
                try {
                    writeSync(fd, chunk);
                } catch (e) {
                    response.destroy();
                    fail(e);
                }
            });
            response.on('error', fail);
            response.on('end', () => {
                if (settled) return;
                const sha256 = hash.digest('hex');
                if (expectedSha256 && sha256 !== expectedSha256.toLowerCase()) {
                    fail(new Error(
                        `SHA-256 mismatch for ${url}: expected ${expectedSha256}, got ${sha256}. Refusing to install.`,
                    ));
                    return;
                }
                try {
                    fsyncSync(fd);
                    closeSync(fd);
                    fd = undefined;
                    renameSync(tmp, dest);
                } catch (e) {
                    fail(e);
                    return;
                }
                settled = true;
                console.log(`roxify: Downloaded ${(received / 1024 / 1024).toFixed(2)} MB (sha256 ${sha256.slice(0, 12)}…)`);
                resolve({ bytes: received, sha256 });
            });
        });
        request.on('error', reject);
        request.on('timeout', () => {
            request.destroy();
            reject(new Error('Request timeout'));
        });
    });
}

async function downloadAsset(assetName, destPath, { executable = false } = {}) {
    const version = resolveVersion();
    const base = `https://github.com/${GITHUB_REPO}/releases/download/v${version}`;
    const url = `${base}/${assetName}`;

    let expectedSha256 = null;
    const checksumData = await fetchBuffer(`${url}.sha256`, {
        maxBytes: MAX_CHECKSUM_BYTES,
        allow404: true,
    }).catch((e) => {
        if (process.env.ROXIFY_REQUIRE_CHECKSUM === '1') throw e;
        console.log(`roxify: Could not fetch checksum for ${assetName}: ${e.message}`);
        return null;
    });
    if (checksumData) {
        expectedSha256 = parseChecksum(checksumData.toString('utf8'));
        if (!expectedSha256) {
            throw new Error(`Unparseable checksum file for ${assetName}; refusing to install.`);
        }
    } else if (process.env.ROXIFY_REQUIRE_CHECKSUM === '1') {
        throw new Error(
            `No .sha256 asset published for ${assetName} v${version} and ROXIFY_REQUIRE_CHECKSUM=1; refusing to install.`,
        );
    } else {
        console.log(`roxify: WARNING: no .sha256 asset for ${assetName} v${version}; download is unverified.`);
    }

    console.log(`roxify: Downloading ${assetName} v${version} from GitHub...`);
    await downloadFile(url, destPath, { expectedSha256 });
    if (executable && platform() !== 'win32') {
        try { chmodSync(destPath, 0o755); } catch { /* best effort */ }
    }
    return true;
}

async function downloadBinary() {
    const binaryName = getPlatformBinary();
    const assetName = getReleaseAssetName();
    if (!binaryName || !assetName) {
        console.log(`roxify: Unsupported platform ${platform()}/${arch()}`);
        return false;
    }
    if (!existsSync(DIST_DIR)) mkdirSync(DIST_DIR, { recursive: true });
    const destPath = join(DIST_DIR, binaryName);
    if (existsSync(destPath)) {
        console.log(`roxify: CLI binary already exists at ${destPath}`);
        return true;
    }
    try {
        await downloadAsset(assetName, destPath, { executable: true });
        console.log(`roxify: CLI binary ready at ${destPath}`);
        return true;
    } catch (e) {
        console.log(`roxify: Download failed: ${e.message}`);
        return false;
    }
}

async function downloadNativeLib() {
    const assetName = getNativeLibAssetName();
    if (!assetName) {
        console.log(`roxify: Unsupported platform for native lib ${platform()}/${arch()}`);
        return false;
    }
    const destPath = join(root, assetName);
    if (existsSync(destPath)) {
        console.log(`roxify: Native lib already exists at ${destPath}`);
        return true;
    }
    try {
        await downloadAsset(assetName, destPath);
        console.log(`roxify: Native lib ready at ${destPath}`);
        return true;
    } catch (e) {
        console.log(`roxify: Native lib download failed: ${e.message}`);
        return false;
    }
}

/** @deprecated Kept for API compatibility; downloads no longer use "latest". */
async function getLatestReleaseVersion() {
    const data = await fetchBuffer(
        `https://api.github.com/repos/${GITHUB_REPO}/releases/latest`,
        { maxBytes: 1024 * 1024 },
    );
    const release = JSON.parse(data.toString('utf8'));
    return String(release.tag_name || '').replace(/^v/, '');
}

module.exports = {
    downloadBinary,
    downloadNativeLib,
    getPlatformBinary,
    getLatestReleaseVersion,
    // Exposed for tests.
    _internals: {
        resolveVersion,
        parseChecksum,
        isAllowedDownloadUrl,
        getReleaseAssetName,
        getNativeLibAssetName,
        MAX_BINARY_BYTES,
    },
};
