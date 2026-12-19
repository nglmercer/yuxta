export {};

const MSG_VIDEO = 0;
const RECONNECT_MS = 1000;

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

const stats = { decoded: 0, chunks: 0, keyframes: 0 };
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
  decoder = new VideoDecoder({
    output: (frame) => {
      ctx.drawImage(frame, 0, 0);
      frame.close();
      stats.decoded += 1;
      show("");
    },
    error: (e) => show(`Video error: ${e.message}`),
  });
  decoder.configure(config);
}

function connect(): void {
  if (!("VideoDecoder" in window)) {
    show("This browser cannot decode video with WebCodecs. Use Chrome, Edge or Safari 16.4 or newer, over https.");
    return;
  }
  const ws = new WebSocket(`wss://${location.host}/ws?t=${encodeURIComponent(token)}`);
  ws.binaryType = "arraybuffer";
  ws.onmessage = (event) => {
    if (typeof event.data === "string") {
      const msg = JSON.parse(event.data);
      if (msg.type === "config") {
        void newDecoder(msg.codec, msg.width, msg.height).then(() => ws.send("keyframe"));
      }
      return;
    }
    const bytes = new Uint8Array(event.data);
    if (bytes[0] !== MSG_VIDEO || decoder === null || decoder.state !== "configured") return;
    const key = bytes[1] === 1;
    if (waitingForKey && !key) return;
    waitingForKey = false;
    const timestamp = Number(new DataView(event.data).getBigUint64(2, true));
    stats.chunks += 1;
    if (key) stats.keyframes += 1;
    decoder.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp, data: bytes.subarray(10) }));
  };
  ws.onclose = (event) => {
    if (event.code === 4001) {
      show("This link has expired. Open the new link or QR code that `yuxta up` shows.");
      return;
    }
    if (event.code === 4002) {
      show("Another device is already connected.");
      return;
    }
    show("Reconnecting...");
    setTimeout(connect, RECONNECT_MS);
  };
}

connect();
