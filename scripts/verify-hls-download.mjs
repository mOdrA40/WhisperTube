import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { createServer as createHttpServer } from "node:http";
import { createServer as createHttpsServer } from "node:https";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { promisify } from "node:util";

const run = promisify(execFile);
const platform = { win32: "windows", darwin: "macos", linux: "linux" }[process.platform];
assert.ok(platform, "Unsupported HLS smoke-test platform");
const args = process.argv.slice(2);
const tls13 = platform !== "windows" || args.includes("--tls13");
const windowsTls = platform === "windows" && tls13;
const [runtimeArgument] = args.filter((arg) => arg !== "--tls13");
const runtime = resolve(runtimeArgument ?? join("src-tauri", "runtime", platform));
const extension = platform === "windows" ? ".exe" : "";
const ffmpeg = join(runtime, `ffmpeg${extension}`);
const ytDlp = join(runtime, `yt-dlp${extension}`);
const scratch = await mkdtemp(join(tmpdir(), "whispertube-hls-"));
const options = { cwd: scratch, timeout: 30_000, maxBuffer: 1024 * 1024 };
const servers = [];

async function listen(server, scheme) {
  servers.push(server);
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return `${scheme}://127.0.0.1:${server.address().port}`;
}

async function fixtureTlsOptions() {
  // A config file works with macOS LibreSSL as well as OpenSSL.
  await writeFile(join(scratch, "openssl.cnf"), `[req]
distinguished_name = subject
x509_extensions = extensions
prompt = no
[subject]
CN = localhost
[extensions]
subjectAltName = IP:127.0.0.1
basicConstraints = critical,CA:TRUE
`);
  await run("openssl", [
    "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
    "-keyout", "key.pem", "-out", "cert.pem", "-config", "openssl.cnf",
  ], options);
  return {
    key: await readFile(join(scratch, "key.pem")),
    cert: await readFile(join(scratch, "cert.pem")),
    minVersion: "TLSv1.3",
    maxVersion: "TLSv1.3",
  };
}

async function normalizedSamples(input) {
  const { stdout } = await run(ffmpeg, [
    "-nostdin", "-loglevel", "error", "-xerror", "-protocol_whitelist", "file",
    "-i", input, "-map", "0:a:0", "-af", "asetpts=N/SR/TB,apad=whole_dur=1",
    "-vn", "-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le", "-f", "s16le", "pipe:1",
  ], { ...options, encoding: "buffer" });
  return stdout.length / 2;
}

try {
  await run(ffmpeg, [
    "-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=2:sample_rate=44100",
    "-c:a", "aac", "-f", "hls", "-hls_time", "1", "-hls_list_size", "0", "fixture.m3u8",
  ], options);
  const files = new Map();
  for (const name of await readdir(scratch)) {
    if (name === "fixture.m3u8" || /^fixture\d+\.ts$/.test(name)) {
      files.set(`/${name}`, await readFile(join(scratch, name)));
    }
  }
  const segments = new Set();
  const tlsRequests = new Set();
  const serveFixture = (request, response) => {
    const data = files.get(request.url);
    if (!data) {
      response.writeHead(404).end();
      return;
    }
    if (request.method === "GET") {
      if (request.url.endsWith(".ts")) segments.add(request.url);
      if (request.socket.getProtocol?.() === "TLSv1.3") tlsRequests.add(request.url);
    }
    response.writeHead(200, {
      "Content-Type": request.url.endsWith(".ts") ? "video/mp2t" : "application/vnd.apple.mpegurl",
      "Content-Length": data.length,
    }).end(data);
  };
  const playlistPath = "/fixture.m3u8";
  const origin = tls13
    ? await listen(createHttpsServer(await fixtureTlsOptions(), serveFixture), "https")
    : await listen(createHttpServer(serveFixture), "http");
  if (windowsTls) {
    // GnuTLS ignores SSL_CERT_FILE, and FFmpeg's HLS demuxer does not copy
    // ca_file to segment connections. Keep the CA local to this fixture:
    // authenticate the delegated playlist and test the HTTPS segments below.
    const segmentOrigin = await listen(createHttpServer(serveFixture), "http");
    const playlist = files.get(playlistPath).toString("utf8");
    files.set(playlistPath, Buffer.from(playlist.replace(/^fixture\d+\.ts$/gm, (name) => `${segmentOrigin}/${name}`)));
  }
  const url = origin + playlistPath;
  const env = { ...process.env, PATH: scratch };
  let sourceArgs = [url];
  let inputArgs = "ffmpeg_i:-loglevel error";
  if (tls13) {
    // Provide the extracted format so only FFmpeg connects to the fixture.
    // The fixture CA can then stay local to FFmpeg's TLS verification.
    await writeFile(join(scratch, "fixture-info.json"), JSON.stringify({
      id: "fixture", title: "Fixture", ext: "mp4", protocol: "m3u8", url, webpage_url: url,
    }));
    sourceArgs = ["--load-info-json", "fixture-info.json"];
    inputArgs += " -tls_verify 1";
    if (windowsTls) inputArgs += " -ca_file cert.pem";
    else env.SSL_CERT_FILE = join(scratch, "cert.pem");
  }

  // Force the delegated path even though this stream also works with native HLS.
  const { stdout, stderr } = await run(ytDlp, [
    "--ignore-config", "--no-plugin-dirs", "--no-cache-dir", "--proxy", "",
    "--ffmpeg-location", ffmpeg,
    "--downloader", "m3u8:ffmpeg", "--downloader-args", inputArgs,
    "--verbose", "--no-simulate", "--print", "after_move:WT_DOWNLOADED_FILE=%(filepath)s",
    "-f", "bestaudio/best", "-o", "source.%(ext)s", ...sourceArgs,
  ], { ...options, env });
  assert.match(stderr, /\[debug\] ffmpeg(?:\.exe)? command line:/, "yt-dlp did not delegate HLS to FFmpeg");
  assert.equal(segments.size, files.size - 1, "FFmpeg did not retrieve every HLS segment");
  const downloaded = stdout.match(/^WT_DOWNLOADED_FILE=(.+)$/m)?.[1].trim();
  assert.ok(downloaded, "yt-dlp did not publish a downloaded file");
  // Decode the same AAC frames locally so encoder delay and padding are included.
  // A successful GET and remux alone do not prove the segment body arrived.
  const expected = await normalizedSamples("fixture.m3u8");
  assert.ok(expected >= 2 * 16000, "Local HLS fixture is shorter than two seconds");
  const checkSamples = (actual) => assert.equal(actual, expected,
    `Incomplete HLS audio: expected ${expected} PCM samples, decoded ${actual}`);
  const partial = await normalizedSamples("fixture0.ts");
  assert.throws(() => checkSamples(partial), /Incomplete HLS audio/);
  checkSamples(await normalizedSamples(downloaded));
  if (windowsTls) {
    for (const segment of segments) {
      await run(ffmpeg, [
        "-nostdin", "-loglevel", "error", "-xerror", "-tls_verify", "1", "-ca_file", "cert.pem",
        "-f", "mpegts", "-i", origin + segment, "-map", "0:a:0", "-f", "null", "-",
      ], { ...options, env });
    }
  }
  if (tls13) {
    assert.deepEqual(tlsRequests, new Set(files.keys()), "FFmpeg did not fetch the playlist and every segment over TLS 1.3");
  }
  console.log(windowsTls
    ? "Bundled yt-dlp and FFmpeg decoded HLS with a TLS 1.3 playlist; FFmpeg also verified and decoded each segment over TLS 1.3."
    : `Bundled yt-dlp and FFmpeg downloaded HLS over ${tls13 ? "TLS 1.3" : "HTTP"} and decoded its audio.`);
} finally {
  await Promise.all(servers.filter((server) => server.listening).map(async (server) => {
    server.close();
    server.closeAllConnections();
    await once(server, "close");
  }));
  await rm(scratch, { recursive: true, force: true });
}
