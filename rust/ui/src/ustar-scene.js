// Canvas artwork and poses adapted from the supplied Ustar 3.0 prototype.
// The scene receives a read-only projection of the native research snapshot.
function mountUstar(canvas, spriteUrls, report) {
    const width = 320, height = 134, ground = 114;
    const site = 196, brickWidth = 20, lift = 12, roof = ground - 60;
    const pile = [[32, ground - 27], [41, ground - 18], [23, ground - 18],
        [50, ground - 9], [32, ground - 9], [14, ground - 9]];
    const slots = [];
    for (let row = 0; row < 5; row++) {
        for (let column = 0; column < 5; column++) {
            if (column !== 2 || row >= 3) {
                slots.push({ x: site + column * brickWidth, y: ground - (row + 1) * lift });
            }
        }
    }
    for (let index = 0; index < 7; index++) {
        slots.push({ x: site + 50, y: roof - 4 - index * 4, roof: true });
    }
    const total = slots.length;
    const g = canvas.getContext("2d");
    const motion = matchMedia("(prefers-reduced-motion: reduce)");
    const initial = { id: null, target: 0, status: "idle", night: false, paused: false, on_ac: false };
    let view = initial;
    let state = "idle", elapsed = 0, clock = 0, step = 0, wave = 0;
    let x = 77, face = 1, pileIndex = 0, blocks = 0, carry = false, flight = null;
    let particles = [], completed = false, catchUp = 0, timer = null, frame = null, last = null;
    let disposed = false, visible = false, ready = false;
    const sprites = spriteUrls.map(url => {
        const sprite = new Image();
        sprite.src = url;
        return sprite;
    });

    const clamp = value => Math.min(1, Math.max(0, value));
    const setState = next => { state = next; elapsed = 0; };
    const playing = () => ready && visible && view.on_ac && !motion.matches && !view.paused;
    const allowed = () => view.id && (view.status === "working" || view.status === "succeeded");
    const canPlace = () => allowed() && blocks < view.target;

    function liveResult() {
        report({ kind: "position", id: view.id, blocks, completed });
    }

    function returnBrick() {
        if (carry || flight) pileIndex = Math.max(0, pileIndex - 1);
        carry = false;
        flight = null;
    }

    function spark(cx, cy, color = "#68f7df", count = 10) {
        for (let index = 0; index < count && particles.length < 48; index++) {
            particles.push({
                x: cx, y: cy, vx: (Math.random() - .5) * 35,
                vy: -8 - Math.random() * 32, life: .45 + Math.random() * .4, color,
            });
        }
    }

    function walk(to, dt, next) {
        const delta = to - x;
        if (Math.abs(delta) < .7) {
            x = to;
            setState(next);
            return;
        }
        face = Math.sign(delta);
        const movement = Math.min(Math.abs(delta), dt * (carry ? 65 : 82));
        x += face * movement;
        step += movement / 8;
    }

    function complete() {
        if (completed || view.status !== "succeeded" || blocks !== total) return;
        completed = true;
        spark(site + 50, roof - 20, "#ffc66e", 26);
        setState("celebrate");
        liveResult();
    }

    function update(dt) {
        elapsed += dt;
        clock += dt;
        wave = Math.max(0, wave - dt);
        for (const particle of particles) {
            particle.life -= dt;
            particle.x += particle.vx * dt;
            particle.y += particle.vy * dt;
            particle.vy += 35 * dt;
        }
        particles = particles.filter(particle => particle.life > 0);
        if (view.status === "succeeded" && !completed) {
            catchUp += dt;
            if (catchUp >= 12) {
                returnBrick();
                blocks = total;
                complete();
                return;
            }
        }
        if (view.status === "offline" || view.status === "paused") return;
        switch (state) {
            case "idle":
                if (allowed()) setState("wake");
                break;
            case "wake":
                if (elapsed > .42) setState(canPlace() ? "toPile" : "waiting");
                break;
            case "waiting":
                if (canPlace()) setState("toPile");
                break;
            case "toPile": {
                if (!canPlace()) { setState("waiting"); break; }
                if (pileIndex === pile.length) {
                    pileIndex = 0;
                    spark(40, ground - 18);
                }
                walk(pile[pileIndex][0] + 18, dt, "pick");
                break;
            }
            case "pick":
                if (!canPlace()) { returnBrick(); setState("waiting"); break; }
                if (elapsed >= .16 && !carry) {
                    const [bx, by] = pile[pileIndex++];
                    carry = true;
                    spark(bx + 9, by + 4, "#68f7df", 4);
                }
                if (elapsed > .57) setState("toSite");
                break;
            case "toSite":
                if (!canPlace()) { returnBrick(); setState("waiting"); break; }
                walk(Math.min(260, Math.max(163, slots[blocks].x - 17)), dt, "place");
                break;
            case "place": {
                const slot = slots[blocks];
                if (!canPlace() || !slot) { returnBrick(); setState("waiting"); break; }
                if (elapsed > .24 && carry) {
                    carry = false;
                    flight = {
                        x: x + 13, y: ground - 26,
                        targetX: slot.roof ? site + 50 : slot.x + brickWidth / 2,
                        targetY: slot.roof ? slot.y : slot.y + lift / 2,
                    };
                }
                if (elapsed > .57 && flight) {
                    flight = null;
                    blocks++;
                    spark(slot.x + (slot.roof ? 0 : 10), slot.y + 5);
                    if (blocks === total) complete();
                    else liveResult();
                }
                if (state === "place" && elapsed > .84) setState(canPlace() ? "toPile" : "waiting");
                break;
            }
            case "celebrate":
                if (elapsed > 1.65) setState("return");
                break;
            case "return":
                walk(77, dt, "sit");
                break;
            case "sit":
                if (elapsed > .30) setState("idle");
                break;
            default:
                break;
        }
    }

    function rect(left, top, w, h, color) {
        g.fillStyle = color;
        g.fillRect(Math.round(left), Math.round(top), w, h);
    }

    function brick(left, top, w = 19, h = 9, tile = false) {
        rect(left, top, w, h, tile ? "#395775" : "#934a3c");
        rect(left + 1, top + 1, w - 2, h - 2, tile ? "#537e9b" : "#d87859");
        rect(left + 1, top + 1, w - 2, 1, tile ? "#85acc6" : "#f5a17b");
        rect(left + 2, top + h - 2, w - 4, 1, "#653a36");
        rect(left + 3, top + 3, w - 6, 1, "#61dfd2");
        rect(left + 5, top + 3, 1, 3, "#61dfd2");
        rect(left + w - 6, top + 2, 1, 3, "#61dfd2");
        rect(left + w - 4, top + 5, 2, 1, "#b4fff2");
    }

    function drawUstar(night) {
        let index = 0, direction = face, y = ground, scale = 1;
        const f = Math.floor(step * 2) % 4;
        if (state === "idle") {
            index = wave > 0 ? (wave > .66 ? 1 : wave > .25 ? 10 : 9) : 1;
            direction = 1; y = ground - 4; scale = 1 + Math.sin(clock * 2.2) * .014;
        } else if (state === "wake") {
            index = elapsed < .13 ? 1 : elapsed < .26 ? 0 : 2;
            direction = 1; y = ground - (elapsed < .13 ? 4 : Math.sin(Math.PI * clamp(elapsed / .42)) * 3);
        } else if (state === "toPile" || state === "return") {
            index = [0, 2, 0, 9][f];
            y -= f % 2;
        } else if (state === "pick") {
            index = elapsed < .16 ? 3 : elapsed < .43 ? 4 : 5;
            direction = index === 5 ? -1 : 1;
        } else if (state === "toSite") {
            index = [5, 6, 5, 6][f];
            y -= f % 2;
        } else if (state === "place") {
            index = elapsed < .13 ? 5 : elapsed < .30 ? 7 : elapsed < .58 ? 8 : elapsed < .72 ? 10 : 0;
            direction = 1;
        } else if (state === "celebrate") {
            index = elapsed % .65 < .32 ? 9 : 10;
            direction = 1; y -= Math.round(Math.abs(Math.sin(elapsed * 6)) * 4);
        } else if (state === "sit") {
            index = elapsed < .13 ? 0 : 1;
            direction = 1; y -= Math.round(clamp(elapsed / .3) * 4);
        } else if (wave > 0) {
            index = 10;
        }
        g.save();
        g.translate(Math.round(x), Math.round(y));
        g.scale(direction, scale);
        g.drawImage(sprites[index], -20, -48, 40, 48);
        g.restore();
        if (state === "idle" && wave <= 0 && clock % 6 > 2.8) {
            g.fillStyle = night ? "#b4cbe6" : "#638694";
            g.font = "bold 7px monospace";
            g.fillText("z", x + 13, ground - 40 - ((clock % 6) - 2.8) * 3);
            if (clock % 6 > 4) g.fillText("Z", x + 20, ground - 48);
        }
        if (state === "wake" || wave > 0) {
            rect(x + 13, ground - 54, 12, 11, "#fff8ed");
            g.fillStyle = "#c76246";
            g.font = "bold 9px monospace";
            g.fillText(wave > 0 ? "♥" : "!", x + 16, ground - 46);
        }
    }

    function roofPath() {
        g.beginPath();
        g.moveTo(site - 6, roof);
        g.lineTo(site + 50, roof - 30);
        g.lineTo(site + 106, roof);
        g.closePath();
    }

    function house(night) {
        rect(site - 4, ground, 108, 3, night ? "#87908d" : "#c6c5b7");
        if (blocks < total) {
            g.save();
            g.strokeStyle = night ? "#9aaab8" : "#899e9b";
            g.globalAlpha = .42;
            g.lineWidth = 1;
            g.setLineDash([3, 3]);
            g.strokeRect(site, roof, 100, 60);
            roofPath();
            g.stroke();
            g.restore();
        }
        for (let i = 0; i < Math.min(blocks, 22); i++) {
            brick(slots[i].x, slots[i].y, brickWidth, lift);
        }
        if (blocks >= 17) {
            rect(site + 39, ground - 35, 22, 35, "#553c34");
            rect(site + 42, ground - 32, 16, 32, "#896650");
            rect(site + 43, ground - 31, 1, 29, "#b48863");
            rect(site + 54, ground - 17, 2, 2, "#ffdc94");
        }
        if (blocks >= 22) {
            for (const left of [site + 7, site + 72]) {
                rect(left, roof + 13, 21, 17, "#694d40");
                rect(left + 2, roof + 15, 17, 13, "#f1ddbc");
                rect(left + 4, roof + 17, 13, 9, night ? "#f3cc78" : "#8cdae6");
                rect(left + 10, roof + 17, 1, 9, "#fff0d4");
                rect(left + 4, roof + 21, 13, 1, "#fff0d4");
            }
        }
        const tiles = Math.max(0, blocks - 22);
        if (tiles) {
            g.save();
            roofPath();
            g.clip();
            const filled = Math.min(30, tiles * 4.5);
            rect(site - 6, roof - filled, 112, filled, "#36566f");
            for (let y = roof - 4; y >= roof - filled; y -= 5) {
                rect(site - 6, y, 112, 1, "#779cb6");
                for (let x = site - 4 + ((roof - y) % 10 === 4 ? 6 : 0); x < site + 106; x += 12) {
                    rect(x, y, 1, 4, "#294559");
                }
            }
            g.restore();
            rect(site - 7, roof - 1, 114, 4, "#294559");
            rect(site - 7, roof - 1, 114, 1, "#89a9bf");
        }
        if (tiles === 7) {
            g.save();
            g.lineWidth = 2;
            g.strokeStyle = "#294559";
            roofPath();
            g.stroke();
            g.restore();
            rect(site + 44, roof - 16, 12, 9, "#284d66");
            rect(site + 46, roof - 14, 8, 5, night ? "#f6c96d" : "#80dce4");
            rect(site + 49, roof - 14, 1, 5, "#e4f4f1");
        }
    }

    function paint() {
        if (!ready || !visible) return;
        const night = view.night;
        g.setTransform(2, 0, 0, 2, 0, 0);
        g.imageSmoothingEnabled = false;
        const sky = night ? ["#202b48", "#344767", "#526480"] : ["#b7e0ed", "#cbeaf0", "#e5f1ee"];
        for (let i = 0; i < 3; i++) rect(0, i * 38, width, 38, sky[i]);
        if (night) {
            for (let i = 0; i < 19; i++) rect((i * 47 + 18) % 310, (i * 13 + 6) % 60, 1, 1, "#d5e4ed");
            rect(275, 13, 9, 9, "#f5e9ba");
            rect(279, 11, 6, 7, sky[0]);
        } else {
            rect(275, 11, 10, 10, "#f6cd65");
            rect(277, 9, 6, 14, "#f6cd65");
            rect(277, 13, 6, 6, "#ffe4a1");
        }
        for (let i = 0; i < 3; i++) {
            const cx = ((i * 105 + clock * (2 + i * .4) + 17) % 350) - 20, cy = 16 + i * 13;
            const cloud = night ? "#61768e" : "#f4fbfa";
            rect(cx, cy, 25, 4, cloud); rect(cx + 4, cy - 3, 14, 3, cloud); rect(cx + 8, cy - 5, 8, 2, cloud);
        }
        const hill = night ? "#3f625f" : "#a6c9b2", farther = night ? "#35534f" : "#8eb9a3";
        rect(0, 101, 122, 11, hill); rect(11, 94, 48, 7, hill); rect(27, 89, 24, 5, hill);
        rect(149, 101, 171, 11, farther); rect(171, 95, 88, 6, farther); rect(203, 90, 41, 5, farther);
        rect(0, ground, width, 4, night ? "#50765e" : "#8bc285");
        rect(0, ground + 4, width, height - ground - 4, night ? "#685644" : "#b58a60");
        rect(0, ground + 13, width, height - ground - 13, night ? "#564738" : "#997049");
        for (let i = 0; i < 12; i++) {
            rect((i * 37 + 4) % 320, 119 + (i * 11) % 11, 3, 1, night ? "#4d4034" : "#96704c");
        }
        house(night);
        rect(12, ground, 69, 2, "#795943");
        for (let i = pile.length - 1; i >= pileIndex; i--) brick(...pile[i], 18, 9);
        brick(65, ground - 8, 23, 8);
        g.globalAlpha = .15; rect(x - 11, ground - 1, 22, 2, "#22382d"); g.globalAlpha = 1;
        drawUstar(night);
        if (flight) {
            const t = clamp((elapsed - .24) / .33);
            const fx = flight.x + (flight.targetX - flight.x) * t;
            const fy = flight.y + (flight.targetY - flight.y) * t - Math.sin(t * Math.PI) * 7;
            g.globalAlpha = .4; rect(fx - 9, fy - 5, 18, 10, "#71ffed"); g.globalAlpha = 1;
            brick(fx - 8, fy - 4, 16, 8, slots[blocks]?.roof);
        }
        for (const p of particles) {
            g.globalAlpha = clamp(p.life * 2);
            rect(p.x, p.y, 2, 2, p.color);
        }
        g.globalAlpha = 1;
        if (state === "celebrate") {
            g.fillStyle = night ? "#f7e1c8" : "#526e61";
            g.font = "bold 8px monospace";
            g.textAlign = "center";
            g.fillText(view.complete_label || "", site + 50, 13);
            g.textAlign = "start";
        }
        if (view.paused) { rect(306, 5, 2, 8, "#8c9a9d"); rect(311, 5, 2, 8, "#8c9a9d"); }
    }

    function stop() {
        if (frame !== null) cancelAnimationFrame(frame);
        if (timer !== null) clearTimeout(timer);
        frame = timer = last = null;
    }

    function schedule() {
        if (disposed || !playing() || timer !== null || frame !== null) return;
        if (view.status === "paused" || view.status === "offline") return;
        const moving = !["idle", "waiting"].includes(state) || wave > 0 || canPlace();
        if (!moving && !allowed()) {
            timer = setTimeout(() => {
                timer = null;
                if (!playing()) return;
                clock += .32;
                paint();
                schedule();
            }, 320);
        } else if (moving) {
            frame = requestAnimationFrame(tick);
        }
    }

    function tick(time) {
        frame = null;
        if (!playing()) return;
        const dt = last === null ? 0 : Math.min(.05, (time - last) / 1000);
        last = time;
        update(dt);
        paint();
        schedule();
    }

    function settleStatic() {
        if (view.status !== "succeeded" || completed || view.paused || !visible) return;
        if (motion.matches || !view.on_ac) {
            returnBrick();
            blocks = total;
            complete();
        }
    }

    let intersects = false;
    function visibility() {
        const next = intersects && document.visibilityState === "visible" && canvas.getClientRects().length > 0;
        if (next !== visible) {
            visible = next;
            report({ kind: "visibility", visible });
        }
        stop();
        if (visible && ready) settleStatic();
        paint();
        schedule();
    }

    const observer = new IntersectionObserver(([entry]) => {
        intersects = entry.isIntersecting;
        visibility();
    });
    observer.observe(canvas);
    document.addEventListener("visibilitychange", visibility);
    motion.addEventListener("change", visibility);
    Promise.all(sprites.map(sprite => sprite.decode())).then(() => {
        if (disposed) return;
        ready = true;
        visibility();
    }, () => {
        if (!disposed) report({ kind: "error" });
    });

    return {
        update(next) {
            if (view.id !== next.id && next.id !== null) {
                returnBrick();
                blocks = catchUp = step = 0;
                completed = false;
                x = 77; face = 1;
                setState("wake");
            }
            if (["failed", "cancelled"].includes(next.status) || (view.id && !next.id && !completed)) {
                returnBrick();
                blocks = 0;
                setState("return");
            }
            view = next;
            stop();
            if (ready) settleStatic();
            paint();
            schedule();
        },
        greet() {
            if (!visible || !ready) return;
            wave = 1.1;
            spark(x, 76, "#ffb394", 4);
            paint();
            schedule();
        },
        dispose() {
            disposed = true;
            stop();
            observer.disconnect();
            document.removeEventListener("visibilitychange", visibility);
            motion.removeEventListener("change", visibility);
        },
    };
}
