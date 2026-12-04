// Live window previews for the pop-ups (AI Launcher, tab search).
//
// The app reports where its preview cards are (SetLive); the shell draws a
// Clutter.Clone of each target window there, in a layer just above all
// windows that follows the app's window (place, fade, scale; see
// Live._makeLayer), so the previews move with it. A clone
// is drawn straight from the window's own texture: a playing video moves,
// nothing is captured or stored, and the app never gets the pixels. Mutter
// keeps a window drawing while a clone of it is on screen (as in the
// overview), even when the pop-up covers it.
//
// Each card: cover fit (centred crop, like GtkPicture's Cover) of the
// window's frame rect minus crop_top (a browser's tab strip and toolbar),
// rounded corners, clipped to the part of the card that is visible (the
// app's scrolled view can't clip what the shell draws).
import Clutter from 'gi://Clutter';
import Cogl from 'gi://Cogl';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Graphene from 'gi://Graphene';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';

import {offscreenTarget, fits} from './glass.js';

const MAX_HOLES = 4;
const FADE_MS = 120;

// Rounded-rect alpha mask over the card, minus up to four rounded holes
// (all in the card's device px; a hole with no width is unused).
const ROUND_DECL = `
uniform vec2 tex_scale; uniform vec2 size; uniform float r;
uniform vec4 h0; uniform vec4 h1; uniform vec4 h2; uniform vec4 h3; uniform vec4 hr;
float box(vec2 p, vec2 c, vec2 half_size, float rad) {
    vec2 q = abs(p - c) - (half_size - vec2(rad));
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - rad;
}
float outside(vec2 p, vec4 h, float rad) {
    if (h.z <= 0.0)
        return 1.0;
    return clamp(box(p, h.xy + h.zw * 0.5, h.zw * 0.5, rad) + 0.5, 0.0, 1.0);
}`;
const ROUND_CODE = `
vec2 p = cogl_tex_coord0_in.xy / tex_scale;
float a = clamp(0.5 - box(p, size * 0.5, size * 0.5, r), 0.0, 1.0);
a *= outside(p, h0, hr.x) * outside(p, h1, hr.y) * outside(p, h2, hr.z) * outside(p, h3, hr.w);
cogl_color_out *= a;
`;

/** Draws its actor through a rounded mask, fresh every paint (a cached
 *  offscreen copy would keep old frames where the window didn't change). */
const RoundEffect = GObject.registerClass(
class AiLauncherLiveRound extends Clutter.Effect {
    _init() {
        super._init();
        this.radius = 0;
        this.holes = []; // [x, y, w, h, radius] in the actor, logical px
        this._t = null;
        this._snippet = Cogl.Snippet.new(Cogl.SnippetHook.FRAGMENT, ROUND_DECL, ROUND_CODE);
    }

    vfunc_paint_node(node, paintContext) {
        const actor = this.get_actor();
        const s = actor.get_resource_scale();
        const width = Math.max(1, Math.ceil(actor.width * s));
        const height = Math.max(1, Math.ceil(actor.height * s));
        const context = paintContext.get_framebuffer().get_context();
        if (!fits(this._t, context, width, height))
            this._t = offscreenTarget(context, width, height, this._snippet);
        const t = this._t;
        const u = (n, ...v) => t.pipeline.set_uniform_float(
            t.pipeline.get_uniform_location(n), v.length, 1, v);
        u('tex_scale', 1 / t.texWidth, 1 / t.texHeight);
        u('size', width, height);
        u('r', Math.min(this.radius * s, width / 2, height / 2));
        const radii = [0, 0, 0, 0];
        for (let i = 0; i < MAX_HOLES; i++) {
            const [x, y, w, h, rad] = this.holes[i] ?? [0, 0, 0, 0, 0];
            u(`h${i}`, x * s, y * s, w * s, h * s);
            radii[i] = Math.min(rad, w / 2, h / 2) * s;
        }
        u('hr', ...radii);
        const a = actor.get_paint_opacity() / 255;
        const color = new Cogl.Color();
        color.init_from_4f(a, a, a, a);
        t.pipeline.set_color(color);

        const layer = Clutter.LayerNode.new_to_framebuffer(t.fb, t.pipeline);
        layer.add_texture_rectangle(new Clutter.ActorBox({x1: 0, y1: 0, x2: actor.width, y2: actor.height}),
            0, 0, width / t.texWidth, height / t.texHeight);
        node.add_child(layer);
        // The actor's own content and children, in device px.
        const scale = new Graphene.Matrix().init_scale(s, s, 1);
        const transform = new Clutter.TransformNode(scale);
        transform.add_child(Clutter.ActorNode.new(actor, -1));
        layer.add_child(transform);
    }

    vfunc_set_actor(actor) {
        if (!actor)
            this._t = null;
        super.vfunc_set_actor(actor);
    }
});

/** One live card: clip (visible part) → card (rounded) → clone. */
class Card {
    constructor(parent) {
        this.clip = new Clutter.Actor({reactive: false, clip_to_allocation: true});
        this.card = new Clutter.Actor({reactive: false, clip_to_allocation: true});
        this.clone = new Clutter.Clone({reactive: false});
        this.round = new RoundEffect();
        this.card.add_effect(this.round);
        this.card.add_child(this.clone);
        this.clip.add_child(this.card);
        parent.add_child(this.clip);
        this.clip.connect('destroy', () => (this._gone = true));
        this._target = null;
        this._item = null;
    }

    /** target: MetaWindow; item: [id, rect, clip, cropTop, radius]. */
    update(target, item) {
        if (target !== this._target) {
            this._target?.disconnectObject(this);
            this._target = target;
            // A resize changes what the cover crop shows.
            target.connectObject('size-changed', () => this._layout(), this);
            this._watchActor(target.get_compositor_private());
        }
        this._item = item;
        this._layout();
    }

    /** The rounded mask redraws the whole card: a frame of the window
     *  only damages what changed in it, and the clone would only redraw
     *  that part. */
    _watchActor(actor) {
        this._source?.disconnectObject(this);
        this._source = actor;
        this.clone.source = actor;
        actor?.connectObject('damaged', () => this.card.queue_redraw(), this);
    }

    _layout() {
        const target = this._target;
        const actor = target?.get_compositor_private();
        if (!actor || !this._item)
            return;
        if (this.clone.source !== actor)
            this._watchActor(actor);
        const [, [x, y, w, h], [cx, cy, cw, ch], cropTop, radius, holes = []] = this._item;
        this.clip.set_position(Math.round(cx), Math.round(cy));
        this.clip.set_size(Math.max(1, Math.round(cw)), Math.max(1, Math.round(ch)));
        this.card.set_position(Math.round(x - cx), Math.round(y - cy));
        this.card.set_size(Math.max(1, Math.round(w)), Math.max(1, Math.round(h)));
        this.round.radius = radius;
        this.round.holes = holes.slice(0, MAX_HOLES)
            .map(([hx, hy, hw, hh, hrad]) => [hx - x, hy - y, hw, hh, hrad]);
        this.card.queue_redraw();

        // The actor is the buffer (with client-side shadows); show only the
        // frame, minus the top crop, covering the card.
        const frame = target.get_frame_rect();
        const buffer = target.get_buffer_rect();
        const top = Math.min(Math.max(0, cropTop), frame.height - 1);
        const fx = frame.x - buffer.x, fy = frame.y - buffer.y + top;
        const fw = frame.width, fh = frame.height - top;
        const s = Math.max(w / fw, h / fh);
        this.clone.set_scale(s, s);
        this.clone.set_position((w - fw * s) / 2 - fx * s, (h - fh * s) / 2 - fy * s);
    }

    destroy() {
        this._target?.disconnectObject(this);
        this._target = null;
        this._source?.disconnectObject(this);
        this._source = null;
        if (!this._gone) // the layer may have taken it already
            this.clip.destroy();
        this._gone = true;
    }
}

/** The live previews in one app's window. */
export class Live {
    constructor() {
        this._windowActor = null;
        this._layer = null;
        this._ownWindow = null;
        this._cards = new Map(); // "window id:n" → Card
        this._items = [];
    }

    /** The app's window (re)appeared. */
    setWindow(metaWindow) {
        const actor = metaWindow?.get_compositor_private() ?? null;
        if (this._waitId) {
            GLib.source_remove(this._waitId);
            this._waitId = 0;
        }
        if (metaWindow && !actor) {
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
        this._clear();
        this._windowActor?.disconnectObject(this);
        this._layer?.destroy();
        this._layer = null;
        this._windowActor = actor;
        this._ownWindow = metaWindow;
        // A new window starts empty: the app sends its cards when it shows.
        this._items = [];
        if (!actor)
            return;
        this._layer = this._makeLayer(actor);
        actor.connectObject('destroy', () => {
            this._clear();
            this._layer?.destroy();
            this._layer = null;
            this._windowActor = null;
            this._ownWindow = null;
            this._items = [];
        }, this);
    }

    /** The cards live just above all windows, not inside the app's window
     *  actor: mutter skips the covered parts of a window while it paints
     *  the window group, and a clone painted in there would miss them too.
     *  The layer follows the window: place, size, fade, scale, and hides
     *  with it (overview). */
    _makeLayer(actor) {
        const layer = new Clutter.Actor({reactive: false});
        Main.uiGroup.insert_child_above(layer, global.window_group);
        layer.add_constraint(new Clutter.BindConstraint({
            source: actor, coordinate: Clutter.BindCoordinate.ALL,
        }));
        for (const p of ['opacity', 'scale-x', 'scale-y', 'translation-x', 'translation-y', 'pivot-point'])
            actor.bind_property(p, layer, p, GObject.BindingFlags.SYNC_CREATE);
        actor.bind_property('mapped', layer, 'visible', GObject.BindingFlags.SYNC_CREATE);
        return layer;
    }

    /** items: [(window id, rect, clip, crop_top, radius, holes)]; resolve(id)
     *  returns the MetaWindow if it may be shown, else null. */
    setItems(items, resolve) {
        this._items = items
            .filter(([, [, , w, h], [, , cw, ch]]) => w > 0 && h > 0 && cw > 0 && ch > 0)
            .map(item => [item, resolve(item[0])])
            .filter(([, win]) => win && win !== this._ownWindow && !win.minimized &&
                win.get_compositor_private());
        this._sync();
    }

    /** Cards are kept per window: one that stays moves, a new one fades
     *  in and one that goes fades out (opening, closing and switching
     *  views fade like the pop-up does). */
    _sync() {
        if (!this._layer || !this._items.length) {
            this._clear();
            return;
        }
        const old = this._cards;
        this._cards = new Map();
        const seen = new Map();
        for (const [item, win] of this._items) {
            const n = seen.get(item[0]) ?? 0;
            seen.set(item[0], n + 1);
            const key = `${item[0]}:${n}`;
            let card = old.get(key);
            old.delete(key);
            if (!card) {
                card = new Card(this._layer);
                card.clip.opacity = 0;
                card.clip.ease({opacity: 255, duration: FADE_MS, mode: Clutter.AnimationMode.EASE_OUT_CUBIC});
            }
            card.update(win, item);
            this._cards.set(key, card);
        }
        this._fadeOut(old.values());
    }

    _fadeOut(cards) {
        for (const card of cards) {
            card.clip.ease({
                opacity: 0, duration: FADE_MS, mode: Clutter.AnimationMode.EASE_OUT_CUBIC,
                onStopped: () => card.destroy(),
            });
        }
    }

    _clear() {
        this._fadeOut(this._cards.values());
        this._cards = new Map();
    }

    clear() {
        this._items = [];
        this._clear();
    }

    destroy() {
        if (this._waitId)
            GLib.source_remove(this._waitId);
        this._waitId = 0;
        this.clear();
        this._layer?.destroy();
        this._layer = null;
        this._windowActor?.disconnectObject(this);
        this._windowActor = null;
        this._ownWindow = null;
    }
}
