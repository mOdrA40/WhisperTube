// Local integration check for the bundled downloader. No account or network access required.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { once } from "node:events";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { promisify } from "node:util";

const run = promisify(execFile);
const platform = { win32: "windows", darwin: "macos", linux: "linux" }[process.platform];
const runtime = resolve(process.argv[2] ?? join("src-tauri", "runtime", platform));
const program = name => join(runtime, name + (platform === "windows" ? ".exe" : ""));
const scratch = await mkdtemp(join(tmpdir(), "whispertube-resume-"));
const requests = [];
const server = createServer();
try {
  const original = join(scratch, "original.mp4");
  await run(program("ffmpeg"), [
    "-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=24",
    "-f", "lavfi", "-i", "sine=frequency=440", "-t", "3", "-c:v", "mpeg4", "-c:a", "aac", original,
  ], { timeout: 30_000 });
  const video = await readFile(original);
  const offsets = [Math.floor(video.length / 3), Math.floor(video.length / 2)];
  const pending = [];
  server.on("request", (req, res) => {
    requests.push(req.headers.range);
    const start = Number(/^bytes=(\d+)-/.exec(req.headers.range)?.[1] ?? 0);
    if (start) res.setHeader("Content-Range", `bytes ${start}-${video.length - 1}/${video.length}`);
    res.writeHead(start ? 206 : 200, { "Content-Length": video.length - start, "Accept-Ranges": "bytes" });
    // Neither client can finish until both HTTP requests are in flight.
    pending.push(() => res.end(video.subarray(start)));
    if (pending.length === offsets.length) pending.forEach(send => send());
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const info = join(scratch, "fixture.json");
  await writeFile(info, JSON.stringify({
    id: "test", title: "Resume", duration: 3, extractor: "vimeo", extractor_key: "Vimeo",
    webpage_url: "https://vimeo.com/123",
    formats: [{ format_id: "360", width: 640, height: 360, vcodec: "mpeg4", acodec: "aac", ext: "mp4",
      url: `http://127.0.0.1:${server.address().port}/file.mp4`, filesize: video.length }],
  }));
  const name = "source.Vimeo.test.http.360.NA.mp4";
  await Promise.all(offsets.map(async (retained, index) => {
    const directory = join(scratch, String(index));
    await mkdir(directory);
    await writeFile(join(directory, name + ".part"), video.subarray(0, retained));
    const { stdout } = await run(program("yt-dlp"), [
      "--ignore-config", "--no-plugin-dirs", "--no-playlist", "--playlist-items", "1",
      "--ffmpeg-location", program("ffmpeg"), "--no-simulate", "--quiet", "--continue", "--part",
      "--restrict-filenames", "--print", "after_move:WT_FILE=%(filepath)j",
      "--print", "before_dl:WT_PLAN=%(requested_formats.:.{format_id,filesize,filesize_approx})j",
      "--progress", "--newline", "--progress-delta", "0.25",
      "--progress-template", "download:WT_DATA=%(progress.{status,downloaded_bytes,total_bytes,total_bytes_estimate,speed,eta})j|%(info.format_id)j",
      "-o",
      "source.%(extractor_key)s.%(id)s.%(protocol)s.%(format_id)s.%(language)s.%(ext)s", "-P", directory,
      "-f", "bv*[height<=360]+ba/b[height<=360]", "--merge-output-format", "mp4", "--remux-video", "mp4",
      "--load-info-json", info,
    ], { timeout: 30_000 });
    const lines = stdout.trim().split(/\r?\n/);
    const samples = lines.filter(line => line.startsWith("WT_DATA=")).map(line => JSON.parse(line.slice(8).split("|")[0]));
    assert.equal(samples.at(-1).status, "finished");
    assert.equal(samples.at(-1).downloaded_bytes, video.length);
    assert.equal(samples.at(-1).total_bytes, video.length);
    assert.ok(samples.every(sample => sample.downloaded_bytes >= retained));
    const result = JSON.parse(lines.find(line => line.startsWith("WT_FILE=")).slice(8));
    assert.equal(resolve(result), resolve(directory, name));
    assert.ok(video.equals(await readFile(result)), "Resumed video differs from original");
  }));
  assert.deepEqual(requests.sort(), offsets.map(offset => "bytes=" + offset + "-").sort());
  console.log("Two simultaneous transfers resumed at distinct offsets with identical MP4 output.");
} finally {
  server.close();
  await rm(scratch, { recursive: true, force: true });
}
