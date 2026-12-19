export {};

const MSG_VIDEO = 0;
const FLAG_KEY = 1;
const FLAG_REFINE = 2;
const RECONNECT_MS = 1000;
const HOLD_MS = 500;
const MOVE_PX = 10;

const canvas = document.getElementById("screen") as HTMLCanvasElement;
const statusBox = document.getElementById("status") as HTMLDivElement;
const full = document.getElementById("full") as HTMLButtonElement;
const ctx = canvas.getContext("2d", { alpha: false, desynchronized: true }) as CanvasRenderingContext2D;

const params = new URLSearchParams(location.search);
const token = params.get("t") ?? localStorage.getItem("yuxta-token") ?? "";
if (params.get("t")) {
  localStorage.setItem("yuxta-token", token);
  history.replaceState(null, "", "/");
}

full.addEventListener("click", () => {
  document.documentElement.requestFullscreen({ navigationUI: "hide" }).catch(() => undefined);
});
document.addEventListener("fullscreenchange", () => {
  full.hidden = document.fullscreenElement !== null;
});

function show(text: string): void {
  statusBox.textContent = text;
  statusBox.hidden = text === "";
}

const stats = { decoded: 0, chunks: 0, keyframes: 0, skipped: 0, latency: "", screenOn: false };
// A decoder slower than the stream would queue frames and fall further behind each second.
const MAX_DECODE_QUEUE = 2;
const SYNC_MS = 2000;
const REPORT_MS = 5000;
const clock = { offsetMs: NaN, rttMs: Infinity, samples: [] as { offsetMs: number; rttMs: number }[] };
let latencies: number[] = [];
let arrivals: number[] = [];
const sharpening = new Set<number>();

function onTime(clientMs: number, serverUs: number): void {
  const rttMs = performance.now() - clientMs;
  clock.samples.push({ offsetMs: serverUs / 1000 - (clientMs + rttMs / 2), rttMs });
  if (clock.samples.length > 10) clock.samples.shift();
  const best = clock.samples.reduce((a, b) => (b.rttMs < a.rttMs ? b : a));
  clock.offsetMs = best.offsetMs;
  clock.rttMs = best.rttMs;
}

function percentile(sorted: number[], p: number): number {
  return sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * p))];
}

setInterval(() => send(`t ${performance.now()}`), SYNC_MS);
setInterval(() => {
  if (latencies.length === 0) return;
  const sorted = latencies.sort((a, b) => a - b);
  const arrived = arrivals.sort((a, b) => a - b);
  const msg = `l ${percentile(sorted, 0.5).toFixed(2)} ${percentile(sorted, 0.95).toFixed(2)} ${clock.rttMs.toFixed(2)} ${sorted.length} ${percentile(arrived, 0.5).toFixed(2)}`;
  stats.latency = msg;
  send(msg);
  latencies = [];
  arrivals = [];
}, REPORT_MS);
(globalThis as unknown as { yuxta: typeof stats }).yuxta = stats;

let decoder: VideoDecoder | null = null;
let waitingForKey = true;

async function pickConfig(codec: string, width: number, height: number): Promise<VideoDecoderConfig | null> {
  for (const hardwareAcceleration of ["prefer-hardware", "no-preference"] as const) {
    const config: VideoDecoderConfig = { codec, codedWidth: width, codedHeight: height, optimizeForLatency: true, hardwareAcceleration };
    const result = await VideoDecoder.isConfigSupported(config).catch(() => null);
    if (result?.supported) return config;
  }
  return null;
}

async function newDecoder(codec: string, width: number, height: number): Promise<void> {
  decoder?.close();
  decoder = null;
  canvas.width = width;
  canvas.height = height;
  waitingForKey = true;
  const config = await pickConfig(codec, width, height);
  if (config === null) {
    show(`This browser cannot decode ${codec} at ${width}x${height}.`);
    return;
  }
  sharpening.clear();
  decoder = new VideoDecoder({
    output: (frame) => {
      ctx.drawImage(frame, 0, 0);
      if (!sharpening.delete(frame.timestamp) && !Number.isNaN(clock.offsetMs)) latencies.push(performance.now() + clock.offsetMs - frame.timestamp / 1000);
      frame.close();
      stats.decoded += 1;
      show("");
    },
    error: (e) => show(`Video error: ${e.message}`),
  });
  decoder.configure(config);
}

let socket: WebSocket | null = null;

// Keeps the device's screen on while it shows the monitor. The browser
// drops the lock whenever the page is hidden, so take it again on return.
let wakeLock: WakeLockSentinel | null = null;

async function keepScreenOn(): Promise<void> {
  if (!("wakeLock" in navigator) || document.visibilityState !== "visible") return;
  if (wakeLock !== null && !wakeLock.released) return;
  try {
    wakeLock = await navigator.wakeLock.request("screen");
    stats.screenOn = true;
    wakeLock.addEventListener("release", () => (stats.screenOn = false));
  } catch {
    wakeLock = null;
  }
}

function letScreenSleep(): void {
  void wakeLock?.release();
  wakeLock = null;
}

document.addEventListener("visibilitychange", () => {
  if (socket?.readyState === WebSocket.OPEN) void keepScreenOn();
});

function send(msg: string): void {
  if (socket?.readyState === WebSocket.OPEN) socket.send(msg);
}

function videoPoint(clientX: number, clientY: number): [number, number] {
  const r = canvas.getBoundingClientRect();
  const scale = Math.min(r.width / canvas.width, r.height / canvas.height);
  const w = canvas.width * scale;
  const h = canvas.height * scale;
  const x = (clientX - r.left - (r.width - w) / 2) / w;
  const y = (clientY - r.top - (r.height - h) / 2) / h;
  return [Math.min(1, Math.max(0, x)), Math.min(1, Math.max(0, y))];
}

function videoPixelsPerCssPixel(): number {
  const r = canvas.getBoundingClientRect();
  return canvas.width / (canvas.width * Math.min(r.width / canvas.width, r.height / canvas.height));
}

function moveTo(clientX: number, clientY: number): void {
  const [x, y] = videoPoint(clientX, clientY);
  send(`m ${x.toFixed(5)} ${y.toFixed(5)}`);
}

type Mode = "idle" | "pending" | "drag" | "held" | "scroll";
let mode: Mode = "idle";
let start = { x: 0, y: 0 };
let last = { x: 0, y: 0 };
let holdTimer = 0;

function centroid(touches: TouchList): { x: number; y: number } {
  let x = 0;
  let y = 0;
  for (const t of Array.from(touches)) {
    x += t.clientX;
    y += t.clientY;
  }
  return { x: x / touches.length, y: y / touches.length };
}

canvas.addEventListener("touchstart", (e) => {
  e.preventDefault();
  void keepScreenOn();
  clearTimeout(holdTimer);
  if (e.touches.length === 1 && mode === "idle") {
    const t = e.touches[0];
    start = { x: t.clientX, y: t.clientY };
    mode = "pending";
    moveTo(t.clientX, t.clientY);
    holdTimer = window.setTimeout(() => {
      if (mode !== "pending") return;
      send("d r");
      send("u r");
      mode = "held";
    }, HOLD_MS);
  } else if (e.touches.length === 2) {
    if (mode === "drag") send("u l");
    mode = "scroll";
    last = centroid(e.touches);
  }
}, { passive: false });

canvas.addEventListener("touchmove", (e) => {
  e.preventDefault();
  if (mode === "scroll" && e.touches.length >= 2) {
    const c = centroid(e.touches);
    const k = videoPixelsPerCssPixel();
    send(`s ${((last.x - c.x) * k).toFixed(2)} ${((last.y - c.y) * k).toFixed(2)}`);
    last = c;
    return;
  }
  if (e.touches.length !== 1) return;
  const t = e.touches[0];
  if (mode === "pending" && Math.hypot(t.clientX - start.x, t.clientY - start.y) > MOVE_PX) {
    clearTimeout(holdTimer);
    send("d l");
    mode = "drag";
  }
  if (mode === "drag") moveTo(t.clientX, t.clientY);
}, { passive: false });

function touchEnd(e: TouchEvent): void {
  e.preventDefault();
  if (e.touches.length > 0) return;
  clearTimeout(holdTimer);
  if (mode === "pending") {
    send("d l");
    send("u l");
  } else if (mode === "drag") {
    send("u l");
  }
  mode = "idle";
}
canvas.addEventListener("touchend", touchEnd, { passive: false });
canvas.addEventListener("touchcancel", touchEnd, { passive: false });

canvas.addEventListener("pointermove", (e) => {
  if (e.pointerType === "mouse") moveTo(e.clientX, e.clientY);
});
canvas.addEventListener("pointerdown", (e) => {
  if (e.pointerType !== "mouse") return;
  moveTo(e.clientX, e.clientY);
  send(e.button === 2 ? "d r" : "d l");
});
canvas.addEventListener("pointerup", (e) => {
  if (e.pointerType !== "mouse") return;
  send(e.button === 2 ? "u r" : "u l");
});
canvas.addEventListener("wheel", (e) => {
  e.preventDefault();
  const k = videoPixelsPerCssPixel();
  send(`s ${(e.deltaX * k).toFixed(2)} ${(e.deltaY * k).toFixed(2)}`);
}, { passive: false });
canvas.addEventListener("contextmenu", (e) => e.preventDefault());

function connect(): void {
  if (!("VideoDecoder" in window)) {
    show("This browser cannot decode video with WebCodecs. Use Chrome, Edge or Safari 16.4 or newer, over https.");
    return;
  }
  const ws = new WebSocket(`wss://${location.host}/ws?t=${encodeURIComponent(token)}`);
  socket = ws;
  clock.samples = [];
  ws.addEventListener("open", () => {
    send(`t ${performance.now()}`);
    void keepScreenOn();
  });
  ws.binaryType = "arraybuffer";
  ws.onmessage = (event) => {
    if (typeof event.data === "string") {
      const msg = JSON.parse(event.data);
      if (msg.type === "time") {
        onTime(msg.client, msg.server_us);
      } else if (msg.type === "config") {
        void newDecoder(msg.codec, msg.width, msg.height).then(() => ws.send("keyframe"));
      }
      return;
    }
    const bytes = new Uint8Array(event.data);
    if (bytes[0] !== MSG_VIDEO || decoder === null || decoder.state !== "configured") return;
    const key = bytes[1] === FLAG_KEY;
    const refine = bytes[1] === FLAG_REFINE;
    if (!key && decoder.decodeQueueSize >= MAX_DECODE_QUEUE) {
      if (!waitingForKey) ws.send("keyframe");
      waitingForKey = true;
    }
    if (waitingForKey && !key) {
      stats.skipped += 1;
      return;
    }
    waitingForKey = false;
    const timestamp = Number(new DataView(event.data).getBigUint64(2, true));
    stats.chunks += 1;
    if (refine) sharpening.add(timestamp);
    else if (!Number.isNaN(clock.offsetMs)) arrivals.push(performance.now() + clock.offsetMs - timestamp / 1000);
    if (key) stats.keyframes += 1;
    decoder.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp, data: bytes.subarray(10) }));
  };
  ws.onclose = (event) => {
    letScreenSleep();
    if (event.code === 4001) {
      show("This link has expired. Open the new link or QR code that `yuxta up` shows.");
      return;
    }
    if (event.code === 4002) {
      show("Another device took over. Reload this page to take it back.");
      return;
    }
    show("Reconnecting...");
    setTimeout(connect, RECONNECT_MS);
  };
}

connect();
