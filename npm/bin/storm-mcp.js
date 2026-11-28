#!/usr/bin/env node
"use strict";

const crypto = require("crypto");
const fs = require("fs");
const os = require("os");
const path = require("path");
const https = require("https");
const { spawn } = require("child_process");

const PKG = require("../package.json");
const VERSION = PKG.version;
const RELEASE_BASE =
  process.env.STORM_MCP_RELEASE_BASE ||
  `https://github.com/m4ohamed/StormMCP/releases/download/v${VERSION}`;

function resolveAsset() {
  const { platform, arch } = process;
  if (platform === "linux" && arch === "x64") {
    return { asset: "storm-mcp-linux-x86_64", binName: "storm-mcp" };
  }
  if (platform === "win32" && arch === "x64") {
    return { asset: "storm-mcp-windows-x86_64.exe", binName: "storm-mcp.exe" };
  }
  console.error(
    `[storm-mcp] Unsupported prebuilt platform: ${platform}/${arch}.\n` +
      `Build from source instead: cargo install --git https://github.com/m4ohamed/StormMCP storm-server`
  );
  process.exit(1);
}

function cacheDir() {
  const base =
    process.platform === "win32"
      ? process.env.LOCALAPPDATA || path.join(os.homedir(), "AppData", "Local")
      : process.env.XDG_CACHE_HOME || path.join(os.homedir(), ".cache");
  return path.join(base, "storm-mcp", `v${VERSION}`);
}

function httpGet(url, redirects = 0) {
  return new Promise((resolve, reject) => {
    if (redirects > 6) {
      return reject(new Error("Too many redirects while downloading storm-mcp"));
    }
    const req = https.get(
      url,
      { headers: { "User-Agent": `storm-mcp-npm/${VERSION}` } },
      (res) => {
        if (
          res.statusCode >= 300 &&
          res.statusCode < 400 &&
          res.headers.location
        ) {
          res.resume();
          return resolve(httpGet(res.headers.location, redirects + 1));
        }
        if (res.statusCode !== 200) {
          res.resume();
          return reject(
            new Error(`Failed to download ${url} (HTTP ${res.statusCode})`)
          );
        }
        resolve(res);
      }
    );
    req.on("error", reject);
  });
}

async function downloadText(url) {
  const res = await httpGet(url);
  return new Promise((resolve, reject) => {
    const chunks = [];
    res.on("data", (c) => chunks.push(c));
    res.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")));
    res.on("error", reject);
  });
}

function parseChecksumForAsset(manifestText, assetName) {
  for (const rawLine of manifestText.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    const match = line.match(/^([a-fA-F0-9]{64})\s+\*?(.+)$/);
    if (match && match[2].trim() === assetName) {
      return match[1].toLowerCase();
    }
  }
  return null;
}

async function downloadAndVerifyBinary(url, dest, expectedSha256) {
  const res = await httpGet(url);
  const tmp = `${dest}.tmp.${process.pid}`;
  const hash = crypto.createHash("sha256");

  await new Promise((resolve, reject) => {
    const out = fs.createWriteStream(tmp);
    res.on("data", (chunk) => hash.update(chunk));
    res.pipe(out);
    res.on("error", (err) => {
      out.destroy();
      try {
        fs.unlinkSync(tmp);
      } catch (_) {}
      reject(err);
    });
    out.on("finish", () => {
      out.close(() => resolve());
    });
    out.on("error", (err) => {
      try {
        fs.unlinkSync(tmp);
      } catch (_) {}
      reject(err);
    });
  });

  if (expectedSha256) {
    const actualSha256 = hash.digest("hex").toLowerCase();
    if (actualSha256 !== expectedSha256) {
      try {
        fs.unlinkSync(tmp);
      } catch (_) {}
      throw new Error(
        `SHA-256 checksum mismatch for ${url}: expected ${expectedSha256}, got ${actualSha256}`
      );
    }
  }

  try {
    if (process.platform !== "win32") {
      fs.chmodSync(tmp, 0o755);
    }
    fs.renameSync(tmp, dest);
  } catch (err) {
    try {
      fs.unlinkSync(tmp);
    } catch (_) {}
    throw err;
  }
}

async function main() {
  const { asset, binName } = resolveAsset();
  const dir = cacheDir();
  const binPath = path.join(dir, binName);

  if (!fs.existsSync(binPath)) {
    fs.mkdirSync(dir, { recursive: true });
    let expectedSha256 = null;
    if (process.env.STORM_MCP_SKIP_CHECKSUM !== "1") {
      const sumsUrl = `${RELEASE_BASE}/SHA256SUMS.txt`;
      const manifest = await downloadText(sumsUrl);
      expectedSha256 = parseChecksumForAsset(manifest, asset);
      if (!expectedSha256) {
        throw new Error(
          `Asset '${asset}' not found in SHA256SUMS.txt at ${sumsUrl}`
        );
      }
    }
    const url = `${RELEASE_BASE}/${asset}`;
    console.error(`[storm-mcp] Downloading ${asset} (v${VERSION})...`);
    await downloadAndVerifyBinary(url, binPath, expectedSha256);
  }

  const child = spawn(binPath, process.argv.slice(2), { stdio: "inherit" });
  child.on("exit", (code, signal) => {
    if (signal) {
      process.kill(process.pid, signal);
    } else {
      process.exit(code ?? 0);
    }
  });
}

main().catch((err) => {
  console.error(`[storm-mcp] ${err.message}`);
  process.exit(1);
});
