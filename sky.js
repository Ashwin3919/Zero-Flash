/* the night sky behind the title: stars, aurora, moonlight, lightning, ridges */
{
  /* ---------- the night sky ---------- */
  const cv = document.getElementById('sky');
  const ctx = cv.getContext('2d');
  const aur = document.createElement('canvas');
  const actx = aur.getContext('2d');
  const motion = document.getElementById('motion');
  const landscape = document.querySelector('.landscape');
  const moonEl = document.getElementById('moon');
  const moonLit = document.getElementById('moonlit');
  let lastLit = '0';
  let moon = { x: 0, y: 0, r: 0 };
  let shoot = null, nextShoot = 2.5;
  const still = matchMedia('(prefers-reduced-motion: reduce)');
  let paused = still.matches;
  let horizon;
  const AUR_SCALE = 5;

  let W = 0, H = 0, DPR = 1;
  let stars = [], sparkles = [];

  // smooth 1-D noise, seeded, so ridges are drawn not pictured
  const hash = (i, s) => { const x = Math.sin(i * 127.1 + s * 311.7) * 43758.5453; return x - Math.floor(x); };
  const noise = (x, s) => { const i = Math.floor(x), f = x - i, u = f * f * (3 - 2 * f); return hash(i, s) * (1 - u) + hash(i + 1, s) * u; };
  const fbm = (x, s, oct) => { let v = 0, a = .5, fr = 1, n = 0; for (let o = 0; o < oct; o++) { v += a * noise(x * fr, s + o * 17); n += a; a *= .5; fr *= 2.03; } return v / n; };

  // far to near: [base y, height, horizontal scale, pan px/s, colour, octaves, seed]
  const ridges = [
    [.04, .12, 240, 5,  '#9c79a5', 7, 1],
    [.07, .11, 200, 11, '#6966aa', 7, 2],
    [.10, .10, 140, 20, '#414e91', 5, 3]
  ];

  function rand(seed) { let s = seed; return () => (s = (s * 16807) % 2147483647) / 2147483647; }

  function resize() {
    DPR = Math.min(window.devicePixelRatio || 1, 2);
    W = cv.clientWidth; H = cv.clientHeight;
    // Keep a visible band of moving mist above the foreground on every crop.
    horizon = Math.max(H * .66, H * .84 - landscape.clientHeight * .35);
    cv.width = Math.round(W * DPR); cv.height = Math.round(H * DPR);
    ctx.setTransform(DPR, 0, 0, DPR, 0, 0);
    const mr = moonEl.getBoundingClientRect(), cr = cv.getBoundingClientRect();
    moon = { x: mr.left - cr.left + mr.width / 2, y: mr.top - cr.top + mr.height / 2, r: mr.width / 2 };
    aur.width = Math.ceil(W / AUR_SCALE); aur.height = Math.ceil(H / AUR_SCALE);

    const r = rand(7);
    const n = Math.round(W * H / 3050);
    stars = Array.from({ length: n }, () => ({
      x: r() * W, y: r() * H * .72, s: r() < .9 ? .5 + r() * .8 : 1.2 + r() * .8,
      p: r() * 6.28, f: .4 + r() * 1.4
    }));
    const cols = ['#ffda79', '#ffe8c9', '#a6daff', '#fff', '#ffbc6e'];
    const mobile = W < 1000;
    const points = mobile ? [
      [.11, .21, 17], [.72, .13, 9], [.92, .4, 10], [.1, .63, 12], [.07, .48, 9]
    ] : [
      [.18, .33, 25], [.81, .42, 22], [.93, .3, 15], [.39, .16, 11], [.71, .18, 15],
      [.11, .56, 13], [.08, .23, 12], [.21, .5, 11], [.91, .54, 9], [.56, .12, 9]
    ];
    sparkles = points.map(([x, y, s], i) => ({
      x: x * W, y: y * H, s, c: cols[i % cols.length], d: 2.6 + (i % 4) * .45, w: i * .9
    }));
  }

  function ridgeY(L, px, t) {
    const [base, amp, scale, speed, , oct, seed] = L;
    const k = Math.max(.55, Math.min(1.2, W / 1400));
    return horizon + H * base - fbm((px + t * speed) / (scale * k), seed, oct) * amp * H;
  }

  // each aurora band is a tiny pre-drawn strip (1 px wide, soft top and tail),
  // stretched into place with drawImage, which every browser draws the same way
  const aurSprite = c => {
    const sp = document.createElement('canvas');
    sp.width = 1; sp.height = 64;
    const g2 = sp.getContext('2d');
    const g = g2.createLinearGradient(0, 0, 0, 64);
    g.addColorStop(0, `rgba(${c},0)`);
    g.addColorStop(.12, `rgba(${c},.55)`);
    g.addColorStop(.35, `rgba(${c},.35)`);
    g.addColorStop(1, `rgba(${c},0)`);
    g2.fillStyle = g;
    g2.fillRect(0, 0, 1, 64);
    return sp;
  };
  const aurBands = [
    { y: .095, sp: aurSprite('65,201,255'), v: .085, ph: 0 },
    { y: .165, sp: aurSprite('139,114,255'), v: .063, ph: 2.1 }
  ];
  function drawAurora(t, boost) {
    const w = aur.width, h = aur.height;
    actx.globalAlpha = 1;
    actx.clearRect(0, 0, w, h);
    for (const b of aurBands) {
      for (let x = 0; x < w; x++) {
        // Fit a full wave across narrow screens so the bright part stays in view.
        const X = x / w * Math.max(W, 1500);
        const top = h * (b.y + .035 * Math.sin(X * .0021 + t * b.v * 2 + b.ph) + .022 * Math.sin(X * .0057 - t * b.v * 3.1));
        const len = h * (.16 + .05 * Math.sin(X * .0033 + t * b.v * 1.7 + b.ph));
        const a = .5 + .5 * Math.sin(X * .0042 + t * b.v * 2.6 + b.ph * 1.3);
        actx.globalAlpha = .14 + a * a * (.58 + boost * .28);
        actx.drawImage(b.sp, 0, 0, 1, 64, x, top, 1, len);
      }
    }
    actx.globalAlpha = 1;
    ctx.save();
    ctx.globalCompositeOperation = 'screen';
    ctx.imageSmoothingEnabled = true;
    ctx.drawImage(aur, 0, 0, W, H);
    ctx.restore();
  }

  function sparklePath(x, y, s, rot) {
    ctx.save(); ctx.translate(x, y); ctx.rotate(rot); ctx.scale(s / 24, s / 24); ctx.translate(-12, -12);
    ctx.beginPath();
    ctx.moveTo(12, 0);
    ctx.bezierCurveTo(12.9, 7.1, 16.9, 11.1, 24, 12);
    ctx.bezierCurveTo(16.9, 12.9, 12.9, 16.9, 12, 24);
    ctx.bezierCurveTo(11.1, 16.9, 7.1, 12.9, 0, 12);
    ctx.bezierCurveTo(7.1, 11.1, 11.1, 7.1, 12, 0);
    ctx.fill();
    ctx.restore();
  }

  /* lightning: rare, short, soft */
  let nextFlash = 4.5, flash = null;
  function makeBolt(t) {
    const r = rand(Math.floor(t * 1000) + 3);
    // strike in the open sky to the left of the moon
    const x0 = W * (W < 820 ? .035 + r() * .05 : .06 + r() * .13);
    const endY = ridgeY(ridges[0], x0, t) + 4;
    const pts = [[x0, -10]];
    let x = x0, y = -10;
    const steps = 14;
    for (let i = 1; i <= steps; i++) {
      y = -10 + (endY + 10) * i / steps;
      x += (r() - .5) * W * .035;
      pts.push([x, y]);
    }
    const bi = 4 + Math.floor(r() * 4);
    const branch = [pts[bi]];
    let bx = pts[bi][0], by = pts[bi][1];
    const dir = r() < .5 ? -1 : 1;
    for (let i = 0; i < 5; i++) { bx += dir * (8 + r() * 18); by += 14 + r() * 16; branch.push([bx, by]); }
    return { t0: t, pts, branch };
  }
  function flashEnv(dt) {
    // two quick pulses then a soft fade, about 0.7 s in all
    if (dt < 0 || dt > .9) return 0;
    const p1 = Math.exp(-((dt - .04) ** 2) / .0016);
    const p2 = .75 * Math.exp(-((dt - .2) ** 2) / .0025);
    const tail = dt > .2 ? .35 * Math.exp(-(dt - .2) * 6) : 0;
    return Math.min(1, p1 + p2 + tail);
  }
  function strokePath(pts, width, alpha, rgb) {
    ctx.beginPath();
    pts.forEach(([x, y], i) => i ? ctx.lineTo(x, y) : ctx.moveTo(x, y));
    ctx.lineWidth = width;
    ctx.strokeStyle = `rgba(${rgb},${alpha})`;
    ctx.stroke();
  }

  function frame(t) {
    const env = flash ? flashEnv(t - flash.t0) : 0;

    // sky
    const g = ctx.createLinearGradient(0, 0, 0, horizon);
    g.addColorStop(0, '#040a20');
    g.addColorStop(.36, '#0f2052');
    g.addColorStop(.66, '#293d8c');
    g.addColorStop(.86, '#635299');
    g.addColorStop(.96, '#de8c9f');
    g.addColorStop(1, '#ffc895');
    ctx.fillStyle = g;
    ctx.fillRect(0, 0, W, H);

    // Pan within the extra width of the foreground, keeping both edges covered.
    const pan = W * .012 * (1 - Math.sin(t * .32));
    landscape.style.transform = `translate3d(${pan}px, 0, 0)`;

    // stars drift and twinkle
    for (const s of stars) {
      const x = ((s.x - t * 2.5) % W + W) % W;
      const a = .52 + .42 * Math.sin(t * s.f + s.p) + env * .3;
      ctx.fillStyle = `rgba(220,230,255,${Math.max(.05, Math.min(1, a)).toFixed(3)})`;
      ctx.fillRect(x, s.y, s.s, s.s);
    }

    drawAurora(t, env);

    // moonlight washing the sky around the moon
    if (moon.r) {
      const mg = ctx.createRadialGradient(moon.x, moon.y, moon.r, moon.x, moon.y, moon.r * 14);
      mg.addColorStop(0, `rgba(150,175,255,${(.16 + env * .1).toFixed(3)})`);
      mg.addColorStop(.35, 'rgba(110,140,240,.05)');
      mg.addColorStop(1, 'rgba(110,140,240,0)');
      ctx.fillStyle = mg;
      ctx.fillRect(0, 0, W, H);
    }

    // a shooting star now and then
    if (shoot) {
      const k = (t - shoot.t0) / shoot.dur;
      if (k >= 1) shoot = null;
      else {
        const e = k * k * (3 - 2 * k);
        const hx = shoot.x + shoot.dx * e, hy = shoot.y + shoot.dy * e;
        const len = 120 * Math.sin(Math.PI * k);
        const n = Math.hypot(shoot.dx, shoot.dy);
        const tx = hx - shoot.dx / n * len, ty = hy - shoot.dy / n * len;
        const sg = ctx.createLinearGradient(tx, ty, hx, hy);
        sg.addColorStop(0, 'rgba(255,255,255,0)');
        sg.addColorStop(1, `rgba(255,246,225,${(.9 * Math.sin(Math.PI * k)).toFixed(3)})`);
        ctx.strokeStyle = sg; ctx.lineWidth = 1.4; ctx.lineCap = 'round';
        ctx.beginPath(); ctx.moveTo(tx, ty); ctx.lineTo(hx, hy); ctx.stroke();
      }
    }

    // sparkles in the sky
    for (const s of sparkles) {
      const ph = Math.sin((t + s.w) * 6.283 / s.d) * .5 + .5;
      const sc = .45 + .55 * ph + env * .25;
      ctx.globalAlpha = Math.min(1, .15 + .8 * ph + env * .4);
      ctx.fillStyle = s.c;
      const rot = ph * Math.PI / 4;
      const base = ctx.globalAlpha;
      ctx.globalAlpha = base * .22;                 // soft glow: a bigger, fainter copy
      sparklePath(s.x, s.y, s.s * sc * 1.9, rot);
      ctx.globalAlpha = base;
      sparklePath(s.x, s.y, s.s * sc, rot);
    }
    ctx.globalAlpha = 1;

    // the flash itself, behind the far ridge
    if (env > .01) {
      ctx.save();
      ctx.fillStyle = `rgba(170,190,255,${(env * .10).toFixed(3)})`;
      ctx.fillRect(0, 0, W, H);
      ctx.lineJoin = 'round'; ctx.lineCap = 'round';
      // glow built from a few wide, faint strokes, then a thin bright core
      for (const [w, a, c] of [[9, .05, '255,150,70'], [4.5, .12, '255,190,120'], [2, .45, '255,236,200'], [1, .95, '255,250,240']]) {
        strokePath(flash.pts, w, (env * a).toFixed(3), c);
        strokePath(flash.branch, w * .6, (env * a * .7).toFixed(3), c);
      }
      ctx.restore();
    }

    // ridges, far to near
    for (let i = 0; i < ridges.length; i++) {
      const L = ridges[i];
      const step = 2;
      ctx.beginPath();
      ctx.moveTo(0, H);
      for (let x = 0; x <= W + step; x += step) {
        ctx.lineTo(x, ridgeY(L, x, t));
      }
      ctx.lineTo(W, H);
      ctx.closePath();
      // Fade each ridge into the mist in the valley below it.
      const base = horizon + L[0] * H;
      const fadeEnd = i === ridges.length - 1 ? horizon + .18 * H : base;
      const mist = ctx.createLinearGradient(0, base - .07 * H, 0, fadeEnd);
      mist.addColorStop(0, L[4]);
      mist.addColorStop(1, i === 0 ? '#dda0b6' : '#8596db');
      ctx.fillStyle = mist;
      ctx.fill();
      if (env > .01 && i === 0) {             // the far ridge catches the light
        ctx.fillStyle = `rgba(255,200,140,${(env * .07).toFixed(3)})`;
        ctx.fill();
      }
    }

    // the moon brightens with the flash (opacity only, cheap and safe in Safari)
    const lit = env > .01 ? env.toFixed(2) : '0';
    if (lit !== lastLit) { moonLit.style.opacity = lit; lastLit = lit; }
  }

  let t = 0, last = null, raf = 0, visible = true;
  function tick(now) {
    if (last === null) last = now;
    t += Math.min(.05, (now - last) / 1000);   // clamp so a hidden tab never jumps
    last = now;
    if (t >= nextFlash) { flash = makeBolt(t); nextFlash = t + 9 + Math.random() * 8; }
    if (flash && t - flash.t0 > 1) flash = null;
    if (t >= nextShoot) {
      shoot = { t0: t, dur: 1.1, x: W * (.5 + Math.random() * .4), y: H * (.04 + Math.random() * .16), dx: -W * (.18 + Math.random() * .1), dy: H * (.12 + Math.random() * .06) };
      nextShoot = t + 10 + Math.random() * 8;
    }
    frame(t);
    raf = requestAnimationFrame(tick);
  }
  function start() {
    cancelAnimationFrame(raf);
    last = null;
    if (paused || !visible || document.hidden) return;
    raf = requestAnimationFrame(tick);
  }

  function setPaused(value) {
    paused = value;
    document.body.classList.toggle('paused', paused);
    motion.title = paused ? 'Play animation' : 'Pause animation';
    motion.setAttribute('aria-label', motion.title);
    if (paused) {
      flash = null;
      shoot = null;
      frame(t);
    }
    start();
  }

  resize();
  setPaused(paused);
  motion.addEventListener('click', () => setPaused(!paused));
  still.addEventListener('change', () => setPaused(still.matches));
  new ResizeObserver(() => {
    resize();
    frame(t);
  }).observe(cv);
  document.addEventListener('visibilitychange', start);
  new IntersectionObserver(([entry]) => {
    visible = entry.isIntersecting;
    start();
  }).observe(cv);
}
