// Frosted "liquid glass" behind the launcher's panel and preview strip.
//
// GTK can't blur what is behind its window on GNOME, so the shell does it:
// the launcher reports where its panes are (SetGlass over D-Bus), and for
// each pane a glass actor is put inside the launcher's window actor, below
// its surface. Whenever that part of the screen is repainted, the glass
//   1. copies what was just painted behind it on every damaged frame (only the
//      damaged part, so it never copies its own earlier output),
//   2. blurs the copy via a pooled GPU Dual Kawase pyramid (5-tap downsample,
//      8-tap tent upsample, zero full-res blur FBO),
//   3. draws it cut to the pane's rounded shape directly onto the stage with
//      the glass look: more saturated colour, light bending at the rim, and a
//      thin specular edge.
// All of it is one chain of paint nodes, in device pixels, tracking what is
// behind 1:1 at the monitor's native refresh rate, while nothing runs when
// nothing behind or in the launcher changes.
import Clutter from 'gi://Clutter';
import Cogl from 'gi://Cogl';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Graphene from 'gi://Graphene';
import Mtk from 'gi://Mtk';
import St from 'gi://St';

const EPSILON = 1 / 1024;
const BEND_WIDTH = 22;   // px of rim where the glass bends light
const BEND_MAX = 14;     // px of displacement at full edge strength
const FADE_MS = 120;     // the launcher's fade-in (its GtkRevealer)

// The stage view being painted: captures only read a view's framebuffer,
// never a screenshot or screencast offscreen. Ref-counted across Glass
// instances so destroying one doesn't detach the other's hook.
let paintedView = null;
let stageRefs = 0;
let stageBeforeId = 0;
let stageAfterId = 0;

const KAWASE_DOWN_DECL = `
uniform vec2 halfpixel;
uniform vec4 bounds;

vec3 kawase_sample(vec2 uv) {
    return texture2D(cogl_sampler0, clamp(uv, bounds.xy, bounds.zw)).rgb;
}
`;

const KAWASE_DOWN_CODE = `
vec2 uv = cogl_tex_coord0_in.st;
vec3 sum = kawase_sample(uv) * 4.0;
sum += kawase_sample(uv - halfpixel);
sum += kawase_sample(uv + halfpixel);
sum += kawase_sample(uv + vec2(halfpixel.x, -halfpixel.y));
sum += kawase_sample(uv - vec2(halfpixel.x, -halfpixel.y));
cogl_color_out = vec4(sum / 8.0, 1.0);
`;

const KAWASE_UP_DECL = `
uniform vec2 halfpixel;
uniform vec4 bounds;

vec3 kawase_sample(vec2 uv) {
    return texture2D(cogl_sampler0, clamp(uv, bounds.xy, bounds.zw)).rgb;
}
`;

const KAWASE_UP_CODE = `
vec2 uv = cogl_tex_coord0_in.st;
vec3 sum = kawase_sample(uv + vec2(-halfpixel.x * 2.0, 0.0));
sum += kawase_sample(uv + vec2(-halfpixel.x, halfpixel.y)) * 2.0;
sum += kawase_sample(uv + vec2(0.0, halfpixel.y * 2.0));
sum += kawase_sample(uv + vec2(halfpixel.x, halfpixel.y)) * 2.0;
sum += kawase_sample(uv + vec2(halfpixel.x * 2.0, 0.0));
sum += kawase_sample(uv + vec2(halfpixel.x, -halfpixel.y)) * 2.0;
sum += kawase_sample(uv + vec2(0.0, -halfpixel.y * 2.0));
sum += kawase_sample(uv + vec2(-halfpixel.x, -halfpixel.y)) * 2.0;
cogl_color_out = vec4(sum / 12.0, 1.0);
`;

const GLASS_DECLARATIONS = `
uniform vec2 box_size;    // actor size in full-res device px
uniform vec4 uv_bounds;   // valid [0..box_size] mapping in source texture: u0, v0, u1, v1
uniform vec4 uv_clamp;    // half-texel-inset clamp region in source texture
uniform vec4 pane;        // the glass inside it: x, y, width, height (px)
uniform float radius;
uniform float saturation;
uniform float bend;       // px of displacement at the rim
uniform float bend_width; // px of rim that bends
uniform float specular;
uniform float px_scale;   // device px per logical px

float rounded_box(vec2 p, vec2 half_size, float r) {
    vec2 q = abs(p) - half_size + r;
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

vec3 glass_sample(vec2 at) {
    vec2 uv = mix(uv_bounds.xy, uv_bounds.zw, at / box_size);
    return texture2D(cogl_sampler0, clamp(uv, uv_clamp.xy, uv_clamp.zw)).rgb;
}
`;

const GLASS_CODE = `
vec2 px = cogl_tex_coord0_in.st * box_size;
vec2 half_size = pane.zw * 0.5;
vec2 p = px - (pane.xy + half_size);
float r = min(radius, min(half_size.x, half_size.y));
float d = rounded_box(p, half_size, r);              // < 0 inside the pane
float inside = clamp(0.5 - d, 0.0, 1.0);             // antialiased edge

// outward normal of the rounded rectangle
vec2 e = vec2(0.5, 0.0);
vec2 n = vec2(rounded_box(p + e.xy, half_size, r) - rounded_box(p - e.xy, half_size, r),
              rounded_box(p + e.yx, half_size, r) - rounded_box(p - e.yx, half_size, r));
n = n / max(length(n), 1e-4);

// Near the rim the glass is curved: it pulls in what is just outside the
// edge, a little more for red than for blue.
float rim = 1.0 - clamp(-d / bend_width, 0.0, 1.0);
float shift = bend * rim * rim;
vec2 at = px + n * shift;
vec3 c = vec3(glass_sample(at + n * shift * 0.08).r,
              glass_sample(at).g,
              glass_sample(at - n * shift * 0.08).b);
float l = dot(c, vec3(0.2126, 0.7152, 0.0722));
c = clamp(mix(vec3(l), c, saturation), 0.0, 1.0);

// Specular edge: a thin bright line, strongest where light from the top
// left hits it, fainter on the opposite side; plus a soft inner sheen.
vec2 light = normalize(vec2(-0.55, -0.85));
float facing = dot(n, light);
float line = 1.0 - smoothstep(0.0, 1.6 * px_scale, abs(d + 0.9 * px_scale));
float glint = line * (0.10 + 0.90 * pow(max(facing, 0.0), 2.0) + 0.45 * pow(max(-facing, 0.0), 3.0));
float sheen = (1.0 - clamp(-d / (9.0 * px_scale), 0.0, 1.0)) * max(facing, 0.0) * 0.35;
c += specular * (glint * 0.55 + sheen * 0.25) * (1.0 - c * 0.5);

cogl_color_out = vec4(c, 1.0) * inside * cogl_color_in.a;
`;

function projectedBox(actor, fb) {
    const modelview = fb.get_modelview_matrix();
    const projection = fb.get_projection_matrix();
    const vx = fb.get_viewport_x(), vy = fb.get_viewport_y();
    const vw = fb.get_viewport_width(), vh = fb.get_viewport_height();
    const pts = [[0, 0], [actor.width, 0], [0, actor.height], [actor.width, actor.height]]
        .map(([x, y]) => {
            const p = projection.transform_vec4(
                modelview.transform_vec4(new Graphene.Vec4().init(x, y, 0, 1)));
            const w = p.get_w();
            return [vx + (p.get_x() / w + 1) * vw / 2, vy + (1 - p.get_y() / w) * vh / 2];
        });
    if (!pts.flat().every(Number.isFinite))
        return null;
    const xs = pts.map(p => p[0]), ys = pts.map(p => p[1]);
    const x = Math.floor(Math.min(...xs) + EPSILON);
    const y = Math.floor(Math.min(...ys) + EPSILON);
    const width = Math.max(1, Math.ceil(Math.max(...xs) - EPSILON) - x);
    const height = Math.max(1, Math.ceil(Math.max(...ys) - EPSILON) - y);
    // the part that is on this framebuffer
    const sx = Math.max(0, x), sy = Math.max(0, y);
    const dx = sx - x, dy = sy - y;
    const cw = Math.max(0, Math.min(width - dx, fb.get_width() - sx));
    const ch = Math.max(0, Math.min(height - dy, fb.get_height() - sy));
    return {x, y, width, height, sx, sy, dx, dy, cw, ch};
}

// Textures are rounded up, so a pane that grows or shrinks a little (the
// strip animating) reuses them instead of allocating every frame.
const roundUp = n => Math.ceil(n / 128) * 128;
const roundUp64 = n => Math.max(64, Math.ceil(n / 64) * 64);

export function offscreenTarget(context, width, height, snippet = null) {
    const texWidth = roundUp(width), texHeight = roundUp(height);
    const texture = Cogl.Texture2D.new_with_size(context, texWidth, texHeight);
    texture.set_components(Cogl.TextureComponents.RGBA);
    texture.allocate();
    const fb = Cogl.Offscreen.new_with_texture(texture);
    fb.allocate();
    fb.orthographic(0, 0, texWidth, texHeight, 0, 1);
    fb.clear4f(Cogl.BufferBit.COLOR, 0, 0, 0, 0);
    const pipeline = Cogl.Pipeline.new(context);
    pipeline.set_layer_texture(0, texture);
    pipeline.set_layer_filters(0, Cogl.PipelineFilter.LINEAR, Cogl.PipelineFilter.LINEAR);
    pipeline.set_layer_wrap_mode(0, Cogl.PipelineWrapMode.CLAMP_TO_EDGE);
    if (snippet)
        pipeline.add_snippet(snippet);
    return {context, texture, fb, pipeline, texWidth, texHeight};
}

function kawaseTarget(context, width, height, snippet) {
    const texWidth = roundUp64(width), texHeight = roundUp64(height);
    const texture = Cogl.Texture2D.new_with_size(context, texWidth, texHeight);
    texture.set_components(Cogl.TextureComponents.RGBA);
    texture.allocate();
    const fb = Cogl.Offscreen.new_with_texture(texture);
    fb.allocate();
    fb.orthographic(0, 0, texWidth, texHeight, 0, 1);
    fb.clear4f(Cogl.BufferBit.COLOR, 0, 0, 0, 0);
    const layerPipe = Cogl.Pipeline.new(context);
    layerPipe.set_layer_texture(0, texture);
    layerPipe.set_layer_filters(0, Cogl.PipelineFilter.LINEAR, Cogl.PipelineFilter.LINEAR);
    layerPipe.set_layer_wrap_mode(0, Cogl.PipelineWrapMode.CLAMP_TO_EDGE);
    const passPipe = Cogl.Pipeline.new(context);
    passPipe.set_layer_filters(0, Cogl.PipelineFilter.LINEAR, Cogl.PipelineFilter.LINEAR);
    passPipe.set_layer_wrap_mode(0, Cogl.PipelineWrapMode.CLAMP_TO_EDGE);
    passPipe.add_snippet(snippet);
    return {context, texture, fb, layerPipe, passPipe, texWidth, texHeight};
}

export const fits = (t, ctx, w, h) => t && t.context === ctx && w <= t.texWidth && h <= t.texHeight;

/** Copies, blurs and draws the glass for its actor. */
const GlassEffect = GObject.registerClass(
class AiLauncherGlassEffect extends Clutter.Effect {
    _init() {
        super._init();
        this.look = {radius: 0, edges: 0, saturation: 1};
        this.pane = [0, 0, 1, 1, 0]; // x, y, w, h, corner radius in the actor
        this._capture = new Map(); // stage view → copy of the screen behind
        this._down = [];           // pooled Kawase downsample levels
        this._up = [];             // pooled Kawase upsample levels
        this._glassPipe = null;
        this._glassCtx = null;
        this._blurOf = null;
        this._blurKey = null;
        this._inHalo = false;
        this._snippet = Cogl.Snippet.new(Cogl.SnippetHook.FRAGMENT, GLASS_DECLARATIONS, null);
        this._snippet.set_replace(GLASS_CODE);
        this._downSnippet = Cogl.Snippet.new(Cogl.SnippetHook.FRAGMENT, KAWASE_DOWN_DECL, null);
        this._downSnippet.set_replace(KAWASE_DOWN_CODE);
        this._upSnippet = Cogl.Snippet.new(Cogl.SnippetHook.FRAGMENT, KAWASE_UP_DECL, null);
        this._upSnippet.set_replace(KAWASE_UP_CODE);
    }

    vfunc_paint_node(node, paintContext) {
        const actor = this.get_actor();
        const view = paintedView;
        const fb = view ? paintContext.get_framebuffer() : null;
        const onView = fb && fb === view.get_framebuffer();
        const box = onView ? projectedBox(actor, fb) : null;
        if (box && box.cw > 0 && box.ch > 0) {
            const t = this._copy(node, actor, view, fb, paintContext, box);
            if (t.filled) {
                this._last = t;
                this._draw(node, actor, t);
            }
        } else if (this._last?.filled) {
            // A screenshot, screencast or clone: show the last copy.
            this._draw(node, actor, this._last);
        } else {
            // Painted offscreen before it ever was on screen (e.g. while the
            // window animates in): try again once it is.
            this._retry(actor);
        }
    }

    _copy(node, actor, view, fb, paintContext, box) {
        const wasHalo = this._inHalo;
        this._inHalo = false;
        const context = fb.get_context();
        let t = this._capture.get(view);
        if (!fits(t, context, box.width, box.height)) {
            if (!this._capture.has(view)) {
                view.connectObject('destroy', () => {
                    if (this._last?.view === view)
                        this._last = null;
                    this._capture.delete(view);
                }, this);
            }
            t = offscreenTarget(context, box.width, box.height);
            t.view = view;
            this._capture.set(view, t);
        }
        const moved = !t.box || ['x', 'y', 'width', 'height', 'cw', 'ch'].some(k => t.box[k] !== box[k]);
        if (moved) {
            t.filled = false; // what's in it came from elsewhere
            t.fillTries = 0;
            t.fb.clear4f(Cogl.BufferBit.COLOR, 0, 0, 0, 0);
        }
        t.box = box;

        // Only what is repainted this frame: elsewhere the framebuffer
        // still holds the last frame, our own glass included.
        let rects = [{x: box.sx, y: box.sy, width: box.cw, height: box.ch}];
        const clip = paintContext.get_redraw_clip();
        if (clip) {
            const layout = view.layout;
            const scale = view.get_scale();
            const lx0 = Math.floor(box.sx / scale);
            const ly0 = Math.floor(box.sy / scale);
            const fullLogical = new Mtk.Rectangle({
                x: layout.x + lx0,
                y: layout.y + ly0,
                width: Math.max(1, Math.ceil((box.sx + box.cw) / scale) - lx0),
                height: Math.max(1, Math.ceil((box.sy + box.ch) / scale) - ly0),
            });
            if (clip.contains_rectangle(fullLogical) !== Mtk.RegionOverlap.IN) {
                rects = [];
                const start = (v, limit) => (Math.floor(v * scale) <= limit
                    ? limit : Math.ceil(v * scale));
                const end = (v, limit) => (Math.ceil(v * scale) >= limit
                    ? limit : Math.floor(v * scale));
                const it = new Mtk.RegionIterator();
                for (it.init(clip); !it.at_end(); it.next()) {
                    const r = it.rectangle;
                    const x = start(r.x - layout.x, box.sx);
                    const y = start(r.y - layout.y, box.sy);
                    const right = end(r.x + r.width - layout.x, box.sx + box.cw);
                    const bottom = end(r.y + r.height - layout.y, box.sy + box.ch);
                    if (right > x && bottom > y)
                        rects.push({x, y, width: right - x, height: bottom - y});
                }
            }
        }
        // A node, so it runs in paint order on every damaged frame: after
        // everything behind has been drawn, with zero throttling.
        if (rects.length) {
            t.version = (t.version ?? 0) + 1;
            const layer = Clutter.LayerNode.new_to_framebuffer(t.fb, t.pipeline);
            const blit = new Clutter.BlitNode(fb);
            for (const r of rects)
                blit.add_blit_rectangle(r.x, r.y, box.dx + r.x - box.sx, box.dy + r.y - box.sy, r.width, r.height);
            layer.add_child(blit);
            node.add_child(layer);
        }
        const missing = Mtk.Region.create_rectangle(
            new Mtk.Rectangle({x: box.sx, y: box.sy, width: box.cw, height: box.ch}));
        for (const r of rects)
            missing.subtract_rectangle(new Mtk.Rectangle(r));
        if (missing.is_empty()) {
            t.filled = true;
            t.fillTries = 0;
        } else if (!t.filled) {
            // Still filling: try at most a couple more frames in case of fractional seams.
            t.fillTries = (t.fillTries ?? 0) + 1;
            if (t.fillTries < 3)
                actor.queue_redraw();
            else
                t.filled = true;
        } else if (rects.length && !wasHalo && (this.look.radius > 0 || this.look.edges > 0)) {
            // Partial damage behind the glass: catch up the outer blur halo
            // on the very next compositor frame (bounded to 1 frame).
            this._nextFrame(actor);
        }
        return t;
    }

    _ensureTarget(pool, idx, context, width, height, snippet) {
        let tgt = pool[idx];
        if (!fits(tgt, context, width, height)) {
            tgt = kawaseTarget(context, width, height, snippet);
            pool[idx] = tgt;
        }
        return tgt;
    }

    _kawasePass(node, src, sw, sh, bounds, dst, dw, dh, hx, hy) {
        const pipe = dst.passPipe;
        pipe.set_layer_texture(0, src.texture);
        pipe.set_uniform_float(pipe.get_uniform_location('halfpixel'), 2, 1, [hx, hy]);
        pipe.set_uniform_float(pipe.get_uniform_location('bounds'), 4, 1, bounds);

        const layer = Clutter.LayerNode.new_to_framebuffer(dst.fb, dst.layerPipe);
        const draw = new Clutter.PipelineNode(pipe);
        draw.add_texture_rectangle(
            new Clutter.ActorBox({x1: 0, y1: 0, x2: dw, y2: dh}),
            0, 0, sw / src.texWidth, sh / src.texHeight);
        layer.add_child(draw);
        node.add_child(layer);
    }

    _draw(node, actor, t) {
        const {width, height, dx, dy, cw, ch} = t.box;
        const s = width / Math.max(1, actor.width); // device px per logical px
        const context = t.context;
        const radius = this.look.radius * s;

        let finalTex = t.texture;
        let uvBounds = [0, 0, width / t.texWidth, height / t.texHeight];
        let uvClamp = [
            (dx + 0.5) / t.texWidth,
            (dy + 0.5) / t.texHeight,
            (dx + cw - 0.5) / t.texWidth,
            (dy + ch - 0.5) / t.texHeight,
        ];

        if (radius >= 1) {
            const levels = Math.max(1, Math.min(5, Math.floor(Math.log2(Math.max(2, radius * 0.5)))));
            const offset = Math.max(0.5, Math.min(3.5, radius / (Math.pow(2, levels) * 1.8)));
            const dims = [[width, height]];
            for (let k = 1; k <= levels; k++)
                dims.push([Math.max(1, Math.ceil(dims[k - 1][0] / 2)), Math.max(1, Math.ceil(dims[k - 1][1] / 2))]);

            const finalLevel = levels === 1 ? 0 : 1;
            const [fw, fh] = dims[finalLevel];
            const finalTarget = this._ensureTarget(this._up, 0, context, fw, fh, this._upSnippet);
            const blurKey = `${t.version}:${width}x${height}:${levels}:${offset.toFixed(2)}`;

            if (this._blurOf !== t || this._blurKey !== blurKey) {
                this._blurOf = t;
                this._blurKey = blurKey;

                // Downsample chain: level 0 (t) -> down[0] (dims[1]) -> ... -> down[levels-1] (dims[levels])
                for (let k = 0; k < levels; k++) {
                    const src = k === 0 ? t : this._down[k - 1];
                    const [sw, sh] = dims[k];
                    const [dw, dh] = dims[k + 1];
                    const dst = this._ensureTarget(this._down, k, context, dw, dh, this._downSnippet);
                    const bounds = k === 0
                        ? uvClamp
                        : [0.5 / src.texWidth, 0.5 / src.texHeight,
                           (sw - 0.5) / src.texWidth, (sh - 0.5) / src.texHeight];
                    this._kawasePass(
                        node, src, sw, sh, bounds, dst, dw, dh,
                        offset / src.texWidth, offset / src.texHeight);
                }

                // Upsample chain: down[levels-1] -> up[levels-2] -> ... -> up[0] (or down[0] -> up[0] if levels==1)
                if (levels === 1) {
                    const src = this._down[0];
                    const [sw, sh] = dims[1];
                    const bounds = [0.5 / src.texWidth, 0.5 / src.texHeight,
                                    (sw - 0.5) / src.texWidth, (sh - 0.5) / src.texHeight];
                    this._kawasePass(
                        node, src, sw, sh, bounds, finalTarget, fw, fh,
                        0.5 * offset / src.texWidth, 0.5 * offset / src.texHeight);
                } else {
                    for (let k = levels - 2; k >= 0; k--) {
                        const src = k === levels - 2 ? this._down[levels - 1] : this._up[k + 1];
                        const [sw, sh] = dims[k + 2];
                        const [dw, dh] = dims[k + 1];
                        const dst = k === 0 ? finalTarget : this._ensureTarget(this._up, k, context, dw, dh, this._upSnippet);
                        const bounds = [0.5 / src.texWidth, 0.5 / src.texHeight,
                                        (sw - 0.5) / src.texWidth, (sh - 0.5) / src.texHeight];
                        this._kawasePass(
                            node, src, sw, sh, bounds, dst, dw, dh,
                            0.5 * offset / src.texWidth, 0.5 * offset / src.texHeight);
                    }
                }
            }

            finalTex = finalTarget.texture;
            uvBounds = [0, 0, fw / finalTarget.texWidth, fh / finalTarget.texHeight];
            uvClamp = [
                0.5 / finalTarget.texWidth,
                0.5 / finalTarget.texHeight,
                (fw - 0.5) / finalTarget.texWidth,
                (fh - 0.5) / finalTarget.texHeight,
            ];
        }

        if (!this._glassPipe || this._glassCtx !== context) {
            this._glassCtx = context;
            this._glassPipe = Cogl.Pipeline.new(context);
            this._glassPipe.set_layer_filters(0, Cogl.PipelineFilter.LINEAR, Cogl.PipelineFilter.LINEAR);
            this._glassPipe.set_layer_wrap_mode(0, Cogl.PipelineWrapMode.CLAMP_TO_EDGE);
            this._glassPipe.add_snippet(this._snippet);
        }
        const gp = this._glassPipe;
        gp.set_layer_texture(0, finalTex);
        const u = (n, ...v) => gp.set_uniform_float(gp.get_uniform_location(n), v.length, 1, v);
        const [px, py, pw, ph, pr] = this.pane;
        u('box_size', width, height);
        u('uv_bounds', ...uvBounds);
        u('uv_clamp', ...uvClamp);
        u('pane', px * s, py * s, pw * s, ph * s);
        u('radius', pr * s);
        u('saturation', this.look.saturation);
        u('bend', BEND_MAX * this.look.edges * s);
        u('bend_width', BEND_WIDTH * s);
        u('specular', this.look.edges);
        u('px_scale', s);
        const a = actor.get_paint_opacity() / 255;
        const color = new Cogl.Color();
        color.init_from_4f(a, a, a, a);
        gp.set_color(color);

        const draw = new Clutter.PipelineNode(gp);
        draw.add_texture_rectangle(
            new Clutter.ActorBox({x1: 0, y1: 0, x2: actor.width, y2: actor.height}),
            0, 0, 1, 1);
        node.add_child(draw);
    }

    _nextFrame(actor) {
        if (this._nextFrameId)
            return;
        this._nextFrameId = GLib.idle_add(GLib.PRIORITY_HIGH_IDLE, () => {
            this._nextFrameId = 0;
            this._inHalo = true;
            actor.queue_redraw();
            return GLib.SOURCE_REMOVE;
        });
    }

    _retry(actor) {
        if (this._retryId)
            return;
        this._retryId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 16, () => {
            this._retryId = 0;
            actor.queue_redraw();
            return GLib.SOURCE_REMOVE;
        });
    }

    vfunc_set_actor(actor) {
        if (!actor) {
            if (this._retryId)
                GLib.source_remove(this._retryId);
            this._retryId = 0;
            if (this._nextFrameId)
                GLib.source_remove(this._nextFrameId);
            this._nextFrameId = 0;
            this._inHalo = false;
            this._blurOf = null;
            this._blurKey = null;
            for (const view of this._capture.keys())
                view.disconnectObject(this);
            this._capture.clear();
            this._down = [];
            this._up = [];
            this._glassPipe = null;
            this._glassCtx = null;
            this._last = null;
        }
        super.vfunc_set_actor(actor);
    }
});

/** One pane of glass. */
class Pane {
    constructor(parent) {
        this.effect = new GlassEffect();
        this.actor = new St.Widget({reactive: false});
        // Fading must not paint it offscreen, where it can't copy the screen.
        this.actor.set_offscreen_redirect(0);
        this.actor.add_effect(this.effect);
        parent.insert_child_at_index(this.actor, 0); // below the window's surface
    }

    update([x, y, w, h, radius, alpha], look) {
        // Some backdrop around the pane for the blur and the bent rim.
        const pad = Math.ceil(look.radius + BEND_MAX + 8);
        const ax = Math.round(x - pad), ay = Math.round(y - pad);
        this.actor.set_position(ax, ay);
        this.actor.set_size(Math.max(1, Math.round(w + 2 * pad)), Math.max(1, Math.round(h + 2 * pad)));
        this.effect.look = look;
        this.effect.pane = [x - ax, y - ay, w, h, radius];
        if (!this.actor.get_transition('opacity'))
            this.actor.opacity = Math.round(255 * alpha);
        this.actor.queue_redraw();
    }

    destroy() {
        this.actor.destroy();
    }
}

/** The glass for the launcher window: one Pane per rectangle it reports. */
export class Glass {
    constructor(settings) {
        this._settings = settings;
        this._windowActor = null;
        this._panes = [];
        this._rects = [];
        this._fadeIn = false;
        if (stageRefs++ === 0) {
            stageBeforeId = global.stage.connect('before-paint', (_stage, view) => (paintedView = view));
            stageAfterId = global.stage.connect('after-paint', () => (paintedView = null));
        }
        settings.connectObject('changed', (_s, key) => {
            if (key.startsWith('glass-'))
                this._sync();
        }, this);
    }

    _look() {
        const s = this._settings;
        return {
            radius: s.get_boolean('glass-blur') ? s.get_int('glass-blur-radius') : 0,
            edges: s.get_boolean('glass-edges') ? s.get_double('glass-edge-strength') : 0,
            saturation: s.get_double('glass-vibrancy'),
        };
    }

    _enabled() {
        const look = this._look();
        return look.radius > 0 || look.edges > 0 || look.saturation !== 1;
    }

    /** The launcher's window (re)appeared. */
    setWindow(metaWindow) {
        const actor = metaWindow?.get_compositor_private() ?? null;
        if (this._waitId) {
            GLib.source_remove(this._waitId);
            this._waitId = 0;
        }
        if (metaWindow && !actor) {
            // Its actor comes right after; look a few times.
            let tries = 10;
            this._waitId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 10, () => {
                if (metaWindow.get_compositor_private() || --tries <= 0) {
                    this._waitId = 0;
                    if (metaWindow.get_compositor_private())
                        this.setWindow(metaWindow);
                    return GLib.SOURCE_REMOVE;
                }
                return GLib.SOURCE_CONTINUE;
            });
            return;
        }
        if (actor === this._windowActor)
            return;
        this._clearPanes();
        this._windowActor?.disconnectObject(this);
        this._windowActor = actor;
        this._fadeIn = true; // with the launcher's own fade
        actor?.connectObject('destroy', () => {
            this._panes = []; // destroyed with it
            this._windowActor = null;
        }, this);
        this._sync();
    }

    /** rects: [x, y, width, height, corner radius, opacity] in the window's
     *  surface coordinates. */
    setRects(rects) {
        this._rects = rects.filter(r => r[2] > 0 && r[3] > 0 && r[5] > 0.01);
        this._sync();
    }

    _sync() {
        if (!this._windowActor || !this._enabled() || !this._rects.length) {
            this._clearPanes();
            return;
        }
        while (this._panes.length > this._rects.length)
            this._panes.pop().destroy();
        const fresh = [];
        while (this._panes.length < this._rects.length) {
            const pane = new Pane(this._windowActor);
            fresh.push(pane);
            this._panes.push(pane);
        }
        const look = this._look();
        this._rects.forEach((r, i) => this._panes[i].update(r, look));
        // The shell eases the fade itself: no per-frame messages.
        if (this._fadeIn) {
            for (const pane of fresh) {
                const target = pane.actor.opacity;
                pane.actor.opacity = 0;
                pane.actor.ease({opacity: target, duration: FADE_MS, mode: Clutter.AnimationMode.EASE_OUT_CUBIC});
            }
        }
        this._fadeIn = false;
    }

    _clearPanes() {
        this._panes.forEach(p => p.destroy());
        this._panes = [];
    }

    destroy() {
        if (this._waitId)
            GLib.source_remove(this._waitId);
        this._waitId = 0;
        this._rects = [];
        this._clearPanes();
        this._windowActor?.disconnectObject(this);
        this._windowActor = null;
        if (--stageRefs <= 0) {
            stageRefs = 0;
            if (stageBeforeId)
                global.stage.disconnect(stageBeforeId);
            if (stageAfterId)
                global.stage.disconnect(stageAfterId);
            stageBeforeId = 0;
            stageAfterId = 0;
            paintedView = null;
        }
        this._settings.disconnectObject(this);
    }
}
