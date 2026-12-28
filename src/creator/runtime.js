// Shared by the editor and each standalone web wallpaper. Keep this module dependency-free.
// The desktop build embeds it verbatim in the exported index.html.
const tau = Math.PI * 2;
const rad = Math.PI / 180;
const bound = (n, lo, hi) => Math.max(lo, Math.min(n, hi));
const fract = (n) => n - Math.floor(n);
const mix = (a, b, t) => a + (b - a) * t;

// Carry fractional frame time forward. Resetting the clock to each actual paint
// would turn a 60 fps project into 48 fps on a 144 Hz display.
export function createFrameClock() {
  let previous,
    previousPlayTime,
    due = 0;
  return (now, fps, immediate = false, playTime = now) => {
    const interval = 1000 / Math.max(1, fps);
    const reset = immediate || previous === undefined || now < previous;
    if (!reset && now + 0.5 < due) return null;
    // Clamp long sleeps in real time. At 3×, a regular 15 fps frame already
    // spans 200 ms of animation time and should advance the full distance.
    const realDelta = previous === undefined ? 0 : now - previous;
    const step = realDelta > 0 ? Math.max(0, playTime - previousPlayTime) : 0;
    const dt = realDelta > 150 ? (step / realDelta) * 150 : step;
    previous = now;
    previousPlayTime = playTime;
    due = (reset || now - due >= interval ? now : due) + interval;
    return dt;
  };
}

function ease(t, curve) {
  switch (curve) {
    case 'hold':
      return 0;
    case 'in':
      return t * t;
    case 'out':
      return t * (2 - t);
    case 'smooth':
      return t * t * (3 - 2 * t);
    default:
      return t;
  }
}

// Only the keyframe timeline repeats. Keep weather, water and video on the
// continuous clock so the whole field never jumps back to its starting pose.
export function loopTime(ms, duration) {
  return ms > duration ? ms % duration : ms;
}

// Keys from pre-2.1 projects carry all four tracks. Cache per-track
// lists by immutable key array, so playback never filters per frame.
const lanes = new WeakMap();
const channels = ['position', 'size', 'rotation', 'opacity'];
function sample(keys, ms, track, fallback) {
  if (!keys.length) return [fallback, fallback, 0];
  let lo = 0,
    hi = keys.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (keys[mid].time <= ms) lo = mid + 1;
    else hi = mid;
  }
  const a = keys[Math.max(0, lo - 1)],
    b = keys[lo] || a;
  return [a, b, a === b ? 0 : ease((ms - a.time) / (b.time - a.time), a.curves?.[track] ?? a.ease)];
}
export function poseAt(layer, ms) {
  const keys = layer.keys;
  let indices = lanes.get(keys);
  if (!indices) {
    const split = keys.some((k) => k.tracks || k.curves);
    indices = split
      ? channels.map((t) => keys.filter((k) => !k.tracks || k.tracks.includes(t)))
      : [];
    lanes.set(keys, indices);
  }
  const position = sample(indices[0] ?? keys, ms, 'position', layer);
  const [a, b, t] = position;
  const [s, d, u] = indices.length ? sample(indices[1], ms, 'size', layer) : position;
  const [r, q, v] = indices.length ? sample(indices[2], ms, 'rotation', layer) : position;
  const [o, p, w] = indices.length ? sample(indices[3], ms, 'opacity', layer) : position;
  return {
    x: mix(a.x, b.x, t),
    y: mix(a.y, b.y, t),
    width: mix(s.width, d.width, u),
    height: mix(s.height, d.height, u),
    rotation: mix(r.rotation, q.rotation, v),
    opacity: mix(o.opacity, p.opacity, w),
  };
}

function ridge(x) {
  return (
    0.25 * Math.sin(x * 7.5 - 0.25) +
    0.095 * Math.sin(x * 18 + 1.3) +
    0.043 * Math.cos(x * 41) +
    0.02 * Math.sin(x * 133) +
    0.012 * Math.cos(x * 279) -
    0.105
  );
}

export function hitLayer(layers, time, x, y) {
  let particle = null;
  for (let i = layers.length - 1; i >= 0; i--) {
    const l = layers[i];
    if (l.hidden || l.locked) continue;
    const p = poseAt(l, time);
    const c = Math.cos(p.rotation * rad),
      s = Math.sin(p.rotation * rad);
    const dx = ((c * (x - p.x) + s * (y - p.y)) * 2) / p.width;
    const dy = ((-s * (x - p.x) + c * (y - p.y)) * 2) / p.height;
    if (Math.abs(dx) > 1 || Math.abs(dy) > 1) continue;
    if (l.kind === 'particles') {
      particle ??= l.id;
      continue;
    }
    if (l.kind === 'shape') {
      if (l.shape === 'ellipse' && dx * dx + dy * dy > 1) continue;
      if (l.shape === 'ridge' && dy / 2 < ridge(dx / 2 + 0.5)) continue;
      if (l.shape === 'triangle' && Math.abs(dx) > (dy + 1) / 2) continue;
    }
    return l.id;
  }
  return particle;
}

export function spectrum(bins) {
  function level(from, to) {
    let sum = 0;
    for (let j = from; j < to; j++)
      sum += Math.max(0, bins[j] || 0) + Math.max(0, bins[j + 64] || 0);
    return bound(Math.sqrt(sum / (2 * (to - from))), 0, 1);
  }
  return { bass: level(0, 8), mid: level(8, 32), treble: level(32, 64) };
}

function colorFromProperty(value, fallback) {
  const rgb = String(value).trim().split(/\s+/).map(Number);
  return rgb.length === 3 && rgb.every(Number.isFinite)
    ? '#' +
        rgb
          .map((n) =>
            Math.round(bound(n, 0, 1) * 255)
              .toString(16)
              .padStart(2, '0'),
          )
          .join('')
    : fallback;
}

export function withProperties(doc, props) {
  return {
    ...doc,
    layers: doc.layers.map((l) => {
      if (!l.controls.length) return l;
      const updated = { ...l };
      for (const name of l.controls) {
        const value = props['tp_' + l.id + '_' + name];
        if (value == null) continue;
        if (name === 'visible')
          updated.hidden = !(value === true || value === 1 || value === 'true');
        if (name === 'text') updated.text = String(value).slice(0, 2048);
        if (name === 'color') updated.color = colorFromProperty(value, l.color);
        if (name === 'opacity' && Number.isFinite(+value)) {
          const scale = bound(+value, 0, 100) / 100;
          updated.opacity = l.opacity * scale;
          updated.keys = l.keys.map((k) => ({ ...k, opacity: k.opacity * scale }));
        }
      }
      return updated;
    }),
  };
}

function shape(ctx, l, w, h) {
  if (l.gradient) {
    const x = Math.cos(l.angle * rad),
      y = Math.sin(l.angle * rad);
    const r = (Math.abs(x) * w + Math.abs(y) * h) / 2;
    const g = ctx.createLinearGradient(-r * x, -r * y, r * x, r * y);
    g.addColorStop(0, l.color);
    g.addColorStop(1, l.gradient);
    ctx.fillStyle = g;
  }
  ctx.beginPath();
  if (l.shape === 'ellipse') ctx.ellipse(0, 0, w / 2, h / 2, 0, 0, tau);
  else if (l.shape === 'triangle') {
    ctx.moveTo(0, -h / 2);
    ctx.lineTo(w / 2, h / 2);
    ctx.lineTo(-w / 2, h / 2);
  } else if (l.shape === 'ridge') {
    ctx.moveTo(-w / 2, h / 2);
    for (let i = 0; i <= 240; i++) {
      const x = i / 240;
      ctx.lineTo((x - 0.5) * w, h * ridge(x));
    }
    ctx.lineTo(w / 2, h / 2);
  } else if (l.radius > 0 && ctx.roundRect)
    ctx.roundRect(-w / 2, -h / 2, w, h, Math.min(l.radius, w / 2, h / 2));
  else ctx.rect(-w / 2, -h / 2, w, h);
  ctx.closePath();
  ctx.fill();
}

function media(ctx, l, element, w, h) {
  if (!element) return;
  const sw = element.videoWidth || element.naturalWidth,
    sh = element.videoHeight || element.naturalHeight;
  if (!sw || !sh || (l.kind === 'video' && element.readyState < 2)) return;
  const scale = (l.fit === 'contain' ? Math.min : Math.max)(w / sw, h / sh);
  const dw = l.fit === 'stretch' ? w : sw * scale,
    dh = l.fit === 'stretch' ? h : sh * scale;
  ctx.save();
  ctx.beginPath();
  ctx.rect(-w / 2, -h / 2, w, h);
  ctx.clip();
  ctx.drawImage(element, -dw / 2, -dh / 2, dw, dh);
  ctx.restore();
}

export function fontPixels(size) {
  return bound(size, 1, 2000);
}

function text(ctx, l, w, h) {
  const lines = l.text.split('\n');
  const size = Math.min(fontPixels(l.fontSize), h / (1.15 * lines.length));
  ctx.textAlign = l.align;
  ctx.textBaseline = 'middle';
  ctx.font =
    (l.bold ? '700 ' : '400 ') +
    size +
    'px "' +
    l.font.replace(/[^a-z0-9 -]/gi, '') +
    '", sans-serif';
  const x = l.align === 'left' ? -w / 2 : l.align === 'right' ? w / 2 : 0;
  for (let i = 0; i < lines.length; i++)
    ctx.fillText(lines[i], x, (i - (lines.length - 1) / 2) * size * 1.15, w);
}

// A deterministic field allows scrubbing backwards without advancing a simulation.
function particles(ctx, l, w, h, seconds) {
  let seed = 73;
  const rand = () => (seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0) / 4294967296;
  const a = ctx.globalAlpha;
  const t = seconds * l.speed;
  ctx.save();
  ctx.beginPath();
  if (l.weather !== 'fog') {
    ctx.rect(-w / 2, -h / 2, w, h);
    ctx.clip();
  }
  ctx.strokeStyle = l.color;
  ctx.lineCap = 'round';
  const fog = l.weather === 'fog';
  const count = bound(l.count, 1, fog ? 48 : 800);
  const unit = Math.min(w, h) / 1080;
  for (let i = 0; i < count; i++) {
    const u = rand(),
      v = rand(),
      depth = rand(),
      phase = rand() * tau;
    const rate = 0.35 + depth * 0.65;
    ctx.globalAlpha = a * rate;
    let x = (u - 0.5) * w;
    if (l.weather === 'rain') {
      const f = fract(v + t * rate * 1.04);
      x = (fract(u - f * 0.12) - 0.5) * w;
      const y = (f - 0.5) * h;
      ctx.lineWidth = unit * (0.7 + depth * 1.9);
      ctx.beginPath();
      ctx.moveTo(x, y);
      ctx.lineTo(x + unit * 7 * rate, y - unit * 33 * rate);
      ctx.stroke();
    } else if (fog) {
      const radius = (0.25 + depth * 0.44) * Math.min(w, h);
      x = (fract(u + t * 0.022 * rate) - 0.5) * (w + 2 * radius);
      const y = (v - 0.5) * h + Math.sin(phase + t * 0.25) * h * 0.07;
      const g = ctx.createRadialGradient(x, y, 0, x, y, radius);
      g.addColorStop(0, l.color + '55');
      g.addColorStop(1, l.color + '00');
      ctx.fillStyle = g;
      ctx.fillRect(x - radius, y - radius, radius * 2, radius * 2);
    } else {
      const snow = l.weather === 'snow',
        sparks = l.weather === 'sparks';
      const f = fract(v + t * rate * (snow ? 0.13 : sparks ? -0.27 : -0.028));
      x += Math.sin(phase + t * rate) * unit * (snow ? 55 : 18);
      const y = (f - 0.5) * h;
      ctx.globalAlpha *= Math.min(1, 6 * f, 6 * (1 - f)) * (0.7 + 0.3 * Math.sin(phase + 2 * t));
      ctx.beginPath();
      ctx.arc(x, y, unit * (0.7 + depth * (snow ? 4 : 2.1)), 0, tau);
      ctx.fill();
    }
  }
  ctx.restore();
}

function paintContent(ctx, l, w, h, t, el) {
  ctx.fillStyle = l.color;
  switch (l.kind) {
    case 'shape':
      shape(ctx, l, w, h);
      break;
    case 'image':
    case 'video':
      media(ctx, l, el, w, h);
      break;
    case 'text':
      text(ctx, l, w, h);
      break;
    case 'particles':
      particles(ctx, l, w, h, t);
      break;
  }
}

export function animated(project) {
  return project.layers.some(
    (l) =>
      !l.hidden &&
      (l.keys.length > 1 ||
        l.kind === 'video' ||
        l.kind === 'particles' ||
        l.water > 0 ||
        l.asset?.endsWith('.gif')),
  );
}

export function createPainter(surface, options = {}) {
  const context = surface.getContext('2d', { alpha: false });
  const elements = new Map();
  let buffer;
  function release(el) {
    el.onload = el.onerror = el.onloadeddata = el.onseeked = null;
    if (el.tagName === 'VIDEO') {
      el.pause();
      el.removeAttribute('src');
      el.load();
    }
  }
  function getMedia(l) {
    if (!l.asset) return;
    let el = elements.get(l.asset);
    if (el) return el;
    const video = l.kind === 'video';
    el = video ? document.createElement('video') : new Image();
    elements.set(l.asset, el);
    el.onerror = () => options.problem?.(l.asset);
    if (options.crossOrigin) el.crossOrigin = 'anonymous';
    if (video) {
      el.loop = true;
      el.muted = true;
      el.playsInline = true;
      el.preload = 'auto';
      el.onseeked = options.redraw;
    }
    const loaded = () => {
      options.redraw?.();
      options.decoded?.(l.asset, el);
    };
    if (video) {
      el.onloadeddata = () => {
        // WebKit can report loadeddata before a paused clip paints into a canvas.
        // For the editor's first poster, seek just inside frame zero and wait for
        // it to paint. Desktop players and clips already in motion skip this.
        if (
          options.decoded &&
          el.paused &&
          !el.seeking &&
          el.currentTime === 0 &&
          Number.isFinite(el.duration) &&
          el.duration > 0
        ) {
          el.onseeked = () => {
            el.onseeked = options.redraw;
            requestAnimationFrame(() => {
              if (elements.get(l.asset) === el) loaded();
            });
          };
          el.currentTime = Math.min(0.005, el.duration / 2);
        } else loaded();
      };
    } else el.onload = loaded;
    el.src = options.resolve ? options.resolve(l.asset) : 'assets/' + l.asset;
    return el;
  }
  function draw(project, ms, state = {}) {
    // A thumbnail can reuse decoded media without changing the visible
    // canvas, playing/seeking videos, or dropping the current media cache.
    const canvas = state.output ?? surface;
    const ctx = state.output ? canvas.getContext('2d', { alpha: false }) : context;
    const t = ms / 1000;
    const time = loopTime(ms, project.duration);
    const scale = state.cover
      ? Math.max(canvas.width / project.width, canvas.height / project.height)
      : canvas.width / project.width;
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.fillStyle = project.background;
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    ctx.translate(
      (canvas.width - project.width * scale) / 2,
      (canvas.height - project.height * scale) / 2,
    );
    ctx.scale(scale, scale);
    const used = new Set();
    for (const l of project.layers) {
      if (l.hidden) continue;
      const p = poseAt(l, time);
      const w = p.width,
        h = p.height;
      const el = getMedia(l);
      if (el) used.add(l.asset);
      if (el && l.kind === 'video' && state.playing !== undefined) {
        if (state.playing) {
          if (el.paused && el.readyState >= 2) void el.play().catch(() => {});
        } else {
          if (!el.paused) el.pause();
          if (
            Number.isFinite(el.duration) &&
            el.duration > 0 &&
            Math.abs(el.currentTime - (t % el.duration)) > 0.04
          )
            el.currentTime = t % el.duration;
        }
      }
      if (p.opacity <= 0) continue;
      const amplitude = (l.audio / 100) * (state.audio?.[l.band] ?? 0);
      const zoom = 1 + amplitude * 0.35;
      ctx.save();
      ctx.translate(
        p.x + l.depth * (state.pointer?.x ?? 0),
        p.y + l.depth * (state.pointer?.y ?? 0),
      );
      ctx.rotate(p.rotation * rad);
      ctx.scale(zoom, zoom);
      ctx.globalAlpha = p.opacity / 100;
      ctx.globalCompositeOperation = l.blend;
      if (l.bloom > 0 || amplitude > 0) {
        ctx.shadowColor = l.color;
        ctx.shadowBlur = Math.min(200, (l.bloom + amplitude * 55) * scale);
      }
      if (l.water > 0 || l.light > 0) {
        // Isolate the layer so its lighting never leaks onto transparent neighbours.
        buffer ||= document.createElement('canvas');
        const ratio = Math.min(scale, 2560 / Math.max(w, h));
        const bw = Math.max(1, Math.round(w * ratio)),
          bh = Math.max(1, Math.round(h * ratio));
        if (buffer.width !== bw) buffer.width = bw;
        if (buffer.height !== bh) buffer.height = bh;
        const b = buffer.getContext('2d');
        b.setTransform(1, 0, 0, 1, 0, 0);
        b.clearRect(0, 0, bw, bh);
        b.save();
        b.translate(bw / 2, bh / 2);
        b.scale(bw / w, bh / h);
        paintContent(b, l, w, h, t, el);
        if (l.light > 0) {
          b.globalCompositeOperation = 'source-atop';
          const g = b.createRadialGradient(-w * 0.22, -h * 0.27, 0, 0, 0, Math.max(w, h) * 0.68);
          g.addColorStop(0, '#fff6ddec');
          g.addColorStop(0.52, '#ffe7bc00');
          g.addColorStop(1, '#0d1946b0');
          b.globalAlpha = l.light / 100;
          b.fillStyle = g;
          b.fillRect(-w / 2, -h / 2, w, h);
        }
        b.restore();
        if (l.water > 0) {
          const rows = Math.min(125, bh);
          for (let j = 0; j < rows; j++) {
            const y = j / rows;
            const dx =
              (Math.sin(y * 32 + t * 2.1) + 0.45 * Math.sin(y * 74 - t * 3)) * l.water * 0.16;
            ctx.drawImage(
              buffer,
              0,
              y * bh,
              bw,
              bh / rows,
              dx - w / 2,
              (y - 0.5) * h,
              w,
              h / rows + 0.5 / scale,
            );
          }
        } else ctx.drawImage(buffer, -w / 2, -h / 2, w, h);
      } else paintContent(ctx, l, w, h, t, el);
      ctx.restore();
    }
    if (state.output) return;
    for (const [key, el] of elements)
      if (!used.has(key)) {
        if (state.preserveMedia && project.layers.some((l) => l.asset === key)) {
          if (el.tagName === 'VIDEO' && !el.paused) el.pause();
          continue;
        }
        release(el);
        elements.delete(key);
      }
  }
  return {
    draw,
    dispose() {
      for (const el of elements.values()) release(el);
      elements.clear();
      buffer = null;
    },
  };
}

/** Run as a desktop wallpaper, including standard Wallpaper Engine web callbacks. */
export function installPlayer(canvas, original) {
  let props = Object.create(null),
    scene = original,
    frame = 0,
    elapsed = 0,
    running = animated(scene),
    immediate = true;
  const clock = createFrameClock();
  let pointer = { x: 0, y: 0 },
    audio = spectrum([]);
  const painter = createPainter(canvas, { redraw: refresh });
  function tick(playTime) {
    frame = 0;
    const dt = clock(
      window.__truongpaper_frame_time ?? playTime,
      Math.min(scene.fps, window.__truongpaper_fps_limit || 60),
      immediate,
      playTime,
    );
    if (dt !== null) {
      if (running) elapsed += dt;
      immediate = false;
      painter.draw(scene, elapsed, { pointer, audio, playing: true, cover: true });
    }
    if (running || dt === null) request();
  }
  function request() {
    if (!frame) frame = requestAnimationFrame(tick);
  }
  function refresh() {
    // A paused or covered desktop may withhold every animation frame. Paint
    // the current pose on load, resize and edits without advancing video.
    painter.draw(scene, elapsed, { pointer, audio, cover: true });
    immediate = true;
    if (running) request();
  }
  function resize() {
    const ratio = Math.min(window.devicePixelRatio || 1, 4096 / Math.max(innerWidth, innerHeight));
    canvas.width = Math.max(1, Math.round(innerWidth * ratio));
    canvas.height = Math.max(1, Math.round(innerHeight * ratio));
    refresh();
  }
  function update() {
    scene = withProperties(original, props);
    running = animated(scene);
    refresh();
  }
  window.wallpaperPropertyListener = {
    applyGeneralProperties(settings) {
      const fps = Number(settings?.fps);
      if (Number.isFinite(fps) && fps > 0) window.__truongpaper_fps_limit = fps;
    },
    applyUserProperties(payload) {
      for (const [name, entry] of Object.entries(payload)) props[name] = entry?.value;
      update();
    },
  };
  window.__truongpaper_creator_update = (doc, values) => {
    original = doc;
    props = values;
    update();
  };
  window.wallpaperRegisterAudioListener?.((bins) => {
    if (!scene.layers.some((l) => l.audio > 0 && !l.hidden)) return;
    audio = spectrum(bins);
    if (!running) request();
  });
  window.addEventListener('mousemove', (event) => {
    pointer = { x: (2 * event.clientX) / innerWidth - 1, y: (2 * event.clientY) / innerHeight - 1 };
    if (!running && scene.layers.some((l) => l.depth && !l.hidden)) request();
  });
  window.addEventListener('resize', resize);
  resize();
}
