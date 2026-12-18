const fs = require('fs');
const https = require('https');
const os = require('os');
const path = require('path');
const { spawn } = require('child_process');

const CLI_NAME = 'git-versioner';
const OWNER_REPO = 'Crown0815/git-versioner';

function info(message) {
  console.log(message);
}

function fail(message) {
  console.error(`::error::${message}`);
  process.exitCode = 1;
}

function getInput(name) {
  const key = `INPUT_${name.toUpperCase()}`;
  return (process.env[key] || '').trim();
}

function isTrue(value) {
  return value.toLowerCase() === 'true';
}

function normalizeActionRef(ref) {
  if (!ref) return '';
  return ref.replace(/^refs\/tags\//, '').replace(/^refs\/heads\//, '');
}

function httpsJson(url) {
  return new Promise((resolve, reject) => {
    const request = https.get(
      url,
      {
        headers: {
          'User-Agent': 'git-versioner-action',
          Accept: 'application/vnd.github+json',
        },
      },
      (response) => {
        const status = response.statusCode || 0;
        let body = '';
        response.setEncoding('utf8');
        response.on('data', (chunk) => {
          body += chunk;
        });
        response.on('end', () => {
          if (status < 200 || status >= 300) {
            reject(new Error(`GitHub API request failed: HTTP ${status}`));
            return;
          }

          try {
            resolve(JSON.parse(body));
          } catch (error) {
            reject(error);
          }
        });
      }
    );

    request.on('error', reject);
  });
}

// Map uses:@ref to the release tag on that commit.
// Moving major branches (e.g. v1) therefore download the vX.Y.Z tag on the branch tip.
async function resolveVersion(actionRef) {
  const ref = normalizeActionRef(actionRef);
  if (!ref) {
    return '';
  }

  const api = `https://api.github.com/repos/${OWNER_REPO}`;
  const commit = await httpsJson(`${api}/commits/${encodeURIComponent(ref)}`);
  const sha = commit.sha;
  if (!sha) {
    throw new Error(`Could not resolve commit for ${OWNER_REPO}@${ref}`);
  }

  const tags = await httpsJson(`${api}/tags?per_page=100`);
  const onCommit = tags.filter((tag) => tag.commit && tag.commit.sha === sha);
  const tag =
    onCommit.find((candidate) => /^v\d+\.\d+\.\d+$/.test(candidate.name)) ||
    onCommit[0];

  if (!tag) {
    // Untagged commits (e.g. uses: $/. on a PR SHA) fall back to the latest release.
    if (/^[0-9a-f]{40}$/i.test(ref)) {
      return '';
    }
    throw new Error(`No release tag found on ${OWNER_REPO}@${ref}`);
  }

  return tag.name;
}

function targetTriple() {
  const platform = process.platform;
  const arch = process.arch;

  if (platform === 'linux') {
    if (arch === 'x64') return 'x86_64-unknown-linux-gnu';
    if (arch === 'ia32') return 'i686-unknown-linux-gnu';
    if (arch === 'arm64') return 'aarch64-unknown-linux-gnu';
  }

  if (platform === 'darwin') {
    if (arch === 'x64') return 'x86_64-apple-darwin';
    if (arch === 'arm64') return 'aarch64-apple-darwin';
  }

  if (platform === 'win32') {
    if (arch === 'x64') return 'x86_64-pc-windows-msvc';
    if (arch === 'ia32') return 'i686-pc-windows-msvc';
    if (arch === 'arm64') return 'aarch64-pc-windows-msvc';
  }

  throw new Error(`Unsupported runner platform: ${platform}/${arch}`);
}

function releaseDownloadUrl(ownerRepo, tag, assetName) {
  const [owner, repo] = ownerRepo.split('/');
  if (!owner || !repo) {
    throw new Error(`Invalid repository name: ${ownerRepo}`);
  }

  const encodedOwner = encodeURIComponent(owner);
  const encodedRepo = encodeURIComponent(repo);
  const encodedAsset = encodeURIComponent(assetName);

  if (tag) {
    return `https://github.com/${encodedOwner}/${encodedRepo}/releases/download/${encodeURIComponent(tag)}/${encodedAsset}`;
  }

  return `https://github.com/${encodedOwner}/${encodedRepo}/releases/latest/download/${encodedAsset}`;
}

function download(url, destination, redirectCount = 0) {
  if (redirectCount > 10) {
    return Promise.reject(new Error('Too many redirects while downloading release asset'));
  }

  const headers = {
    'User-Agent': 'git-versioner-action',
    Accept: 'application/octet-stream',
  };

  return new Promise((resolve, reject) => {
    const request = https.get(url, { headers }, (response) => {
      const status = response.statusCode || 0;

      if ([301, 302, 303, 307, 308].includes(status)) {
        response.resume();
        const location = response.headers.location;
        if (!location) {
          reject(new Error(`Release asset redirect did not include a Location header (${status})`));
          return;
        }

        const nextUrl = new URL(location, url).toString();
        download(nextUrl, destination, redirectCount + 1).then(resolve, reject);
        return;
      }

      if (status < 200 || status >= 300) {
        response.resume();
        reject(new Error(`Failed to download release asset: HTTP ${status}`));
        return;
      }

      const file = fs.createWriteStream(destination, { mode: 0o755 });
      response.pipe(file);
      file.on('finish', () => file.close(resolve));
      file.on('error', reject);
    });

    request.on('error', reject);
  });
}

function buildArgs() {
  const args = [];

  [
    'path',
    'main-branch',
    'release-branch',
    'feature-branch',
    'feature-branch-name-limit',
    'tag-prefix',
    'pre-release-tag',
    'patch-pre-release-tag',
    'commit-message-incrementing',
    'assembly-informational-format',
    'config',
  ].forEach((name) => {
    const value = getInput(name);
    if (value) args.push(`--${name}`, value);
  });

  [
    'continuous-delivery',
    'as-release',
    'show-config',
    'verbose',
  ].forEach((name) => {
    if (isTrue(getInput(name))) args.push(`--${name}`);
  });

  return args;
}

function run(binary, args) {
  return new Promise((resolve, reject) => {
    const child = spawn(binary, args, {
      env: process.env,
      stdio: 'inherit',
      windowsHide: true,
    });

    child.on('error', reject);
    child.on('close', (code, signal) => {
      if (signal) {
        reject(new Error(`${CLI_NAME} exited due to signal ${signal}`));
        return;
      }

      resolve(code || 0);
    });
  });
}

async function main() {
  const actionRef = normalizeActionRef(process.env.GITHUB_ACTION_REF || '');
  const version = await resolveVersion(actionRef);
  const target = targetTriple();
  const executableSuffix = process.platform === 'win32' ? '.exe' : '';
  const assetName = `${CLI_NAME}-${target}${executableSuffix}`;
  const url = releaseDownloadUrl(OWNER_REPO, version, assetName);
  const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), `${CLI_NAME}-`));
  const binary = path.join(tempDir, `${CLI_NAME}${executableSuffix}`);

  if (version) {
    if (actionRef && actionRef !== version) {
      info(`Resolved ${OWNER_REPO}@${actionRef} to release ${version}`);
    }
    info(`Downloading ${assetName} from ${OWNER_REPO}@${version}`);
  } else {
    info(`Downloading ${assetName} from the latest ${OWNER_REPO} release`);
  }

  await download(url, binary);

  if (process.platform !== 'win32') {
    fs.chmodSync(binary, 0o755);
  }

  const args = buildArgs();

  info(`Running ${binary} with args ${args.join(' ')}`);
  process.exitCode = await run(binary, args);
}

main().catch((error) => {
  fail(error instanceof Error ? error.message : String(error));
});
