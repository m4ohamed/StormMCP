#!/usr/bin/env node
"use strict";

const fs = require("fs");
const os = require("os");
const path = require("path");
const https = require("https");
const { spawn } = require("child_process");

const PKG = require("../package.json");
const VERSION = PKG.version;
const RELEASE_BASE =
  process.env.STORM_MCP_RELEASE_BASE ||
  "https://github.com/m4ohamed/StormMCP/releases/download/latest";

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

function downloadFile(url, dest, redirects = 0) {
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
          return resolve(downloadFile(res.headers.location, dest, redirects + 1));
        }
        if (res.statusCode !== 200) {
          res.resume();
          return reject(
            new Error(`Failed to download ${url} (HTTP ${res.statusCode})`)
          );
        }
        const tmp = `${dest}.tmp.${process.pid}`;
        const out = fs.createWriteStream(tmp);
        res.pipe(out);
        out.on("finish", () => {
          out.close(() => {
            try {
              if (process.platform !== "win32") {
                fs.chmodSync(tmp, 0o755);
              }
              fs.renameSync(tmp, dest);
              resolve();
            } catch (err) {
              try {
                fs.unlinkSync(tmp);
              } catch (_) {}
              reject(err);
            }
          });
        });
        out.on("error", (err) => {
          try {
            fs.unlinkSync(tmp);
          } catch (_) {}
          reject(err);
        });
      }
    );
    req.on("error", reject);
  });
}

async function main() {
  const { asset, binName } = resolveAsset();
  const dir = cacheDir();
  const binPath = path.join(dir, binName);

  if (!fs.existsSync(binPath)) {
    fs.mkdirSync(dir, { recursive: true });
    const url = `${RELEASE_BASE}/${asset}`;
    console.error(`[storm-mcp] Downloading ${asset} (v${VERSION})...`);
    await downloadFile(url, binPath);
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
