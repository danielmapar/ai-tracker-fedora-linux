// Custom Cairo widgets (AuRing, AuBar, AuTimeline, AuProgress) and St/Clutter actor helpers.

import Cairo from 'cairo';
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Gio from 'gi://Gio';
import Pango from 'gi://Pango';
import St from 'gi://St';

import {clamp, localMidnight, nowS} from './format.js';
import {LEVELS} from './constants.js';

// Unique GType names per module instance so in-place hot-reload never hits GType collisions.
export const UID = GLib.uuid_string_random().replaceAll('-', '').slice(0, 12);
export const ALIGN = Clutter.ActorAlign;
export const EASE_OUT = Clutter.AnimationMode.EASE_OUT_CUBIC;

const RING_ANIM_MS = 420;

const rgba = c => [c.red / 255, c.green / 255, c.blue / 255, c.alpha / 255];

function themeColor(node, prop, fallback) {
    const [found, color] = node.lookup_color(prop, false);
    return found ? rgba(color) : fallback;
}

function themeDouble(node, prop, fallback) {
    const [found, value] = node.lookup_double(prop, false);
    return found ? value : fallback;
}

function colorsEqual(a, b) {
    return Math.abs(a[0] - b[0]) < 1e-3 && Math.abs(a[1] - b[1]) < 1e-3 &&
        Math.abs(a[2] - b[2]) < 1e-3 && Math.abs(a[3] - b[3]) < 1e-3;
}

function fillCircle(cr, x, y, r, c) {
    cr.newPath();
    cr.setSourceRGBA(...c);
    cr.arc(x, y, r, 0, 2 * Math.PI);
    cr.fill();
}

function pillPath(cr, x, y, w, h) {
    const r = Math.min(h / 2, w / 2);
    cr.newPath();
    cr.arc(x + r, y + r, r, Math.PI / 2, 3 * Math.PI / 2);
    cr.arc(x + w - r, y + r, r, -Math.PI / 2, Math.PI / 2);
    cr.closePath();
}

// Usage ring with cached theme lookups and circumference-scaled arc segmentation.
// Animates only the decorative arc; numeric percentages stay authoritative at all times.
export const AuRing = GObject.registerClass({
    GTypeName: `AgentUsageRing_${UID}`,
    Properties: {
        'value': GObject.ParamSpec.double('value', 'Value', 'Displayed arc percentage',
            GObject.ParamFlags.READWRITE, 0, 100, 0),
    },
}, class AuRing extends St.DrawingArea {
    _init({target = null, pace = null, ...params} = {}) {
        super._init(params);
        this._target = target === null ? null : clamp(target, 0, 100);
        this._value = this._target ?? 0;
        this._pace = pace;
        this._theme = null;
    }

    get value() {
        return this._value ?? 0;
    }

    set value(v) {
        if (this._value === v)
            return;
        this._value = v;
        this.notify('value');
        this.queue_repaint();
    }

    set pace(p) {
        if (this._pace === p)
            return;
        this._pace = p;
        this.queue_repaint();
    }

    vfunc_style_changed() {
        super.vfunc_style_changed();
        this._theme = null;
        this.queue_repaint();
    }

    _getTheme() {
        if (this._theme)
            return this._theme;
        const node = this.get_theme_node();
        const fg = rgba(node.get_foreground_color());
        const track = themeColor(node, '-au-ring-track', [1, 1, 1, 0.1]);
        const c0 = themeColor(node, '-au-ring-from', fg);
        const c1 = themeColor(node, '-au-ring-to', c0);
        const paceColor = themeColor(node, '-au-ring-pace', [1, 1, 1, 0.9]);
        const thickness = themeDouble(node, '-au-ring-thickness', 0.1);
        this._theme = {track, c0, c1, paceColor, thickness, sameColor: colorsEqual(c0, c1)};
        return this._theme;
    }

    animateFrom(from) {
        if (this._target === null)
            return;
        this.remove_transition('value');
        if (!St.Settings.get().enable_animations || Math.abs(this._target - from) < 0.5) {
            this.value = this._target;
            return;
        }
        this.value = clamp(from, 0, 100);
        this.ease_property('value', this._target, {duration: RING_ANIM_MS, mode: EASE_OUT});
    }

    finish() {
        this.remove_transition('value');
        if (this._target !== null)
            this.value = this._target;
    }

    vfunc_repaint() {
        const cr = this.get_context();
        const [w, h] = this.get_surface_size();
        if (w <= 0 || h <= 0) {
            cr.$dispose();
            return;
        }
        const {track, c0, c1, paceColor, thickness, sameColor} = this._getTheme();
        const size = Math.min(w, h);
        const lw = Math.max(2, Math.round(size * thickness));
        const halo = Math.round(lw * 0.6);
        const r = (size - lw - halo) / 2;
        if (r <= 0) {
            cr.$dispose();
            return;
        }
        const cx = w / 2;
        const cy = h / 2;
        const TAU = 2 * Math.PI;
        const top = -Math.PI / 2;

        cr.setLineWidth(lw);
        cr.setSourceRGBA(...track);
        cr.arc(cx, cy, r, 0, TAU);
        cr.stroke();

        const frac = this._target === null ? 0 : clamp(this._value / 100, 0, 1);
        if (frac > 0.002) {
            const end = top + frac * TAU;
            // Soft halo underneath the arc.
            cr.setLineCap(Cairo.LineCap.ROUND);
            cr.setLineWidth(lw + halo);
            cr.setSourceRGBA(c1[0], c1[1], c1[2], 0.16 * c1[3]);
            cr.newPath();
            cr.arc(cx, cy, r, top, end);
            cr.stroke();

            if (sameColor) {
                cr.setLineCap(Cairo.LineCap.ROUND);
                cr.setLineWidth(lw);
                cr.setSourceRGBA(...c0);
                cr.newPath();
                cr.arc(cx, cy, r, top, end);
                cr.stroke();
            } else {
                // Conic gradient approximation scaled to actual pixel circumference (max 48 segments).
                cr.setLineCap(Cairo.LineCap.BUTT);
                cr.setLineWidth(lw);
                const span = end - top;
                const steps = Math.max(6, Math.min(48, Math.ceil(frac * Math.PI * r / 2)));
                const [r0, g0, b0, a0] = c0;
                const dr = c1[0] - r0;
                const dg = c1[1] - g0;
                const db = c1[2] - b0;
                const da = c1[3] - a0;
                for (let i = 0; i < steps; i++) {
                    const a = top + span * (i / steps);
                    const b = top + span * ((i + 1) / steps) + (i < steps - 1 ? 0.014 : 0);
                    const t = (i + 0.5) / steps;
                    cr.setSourceRGBA(r0 + dr * t, g0 + dg * t, b0 + db * t, a0 + da * t);
                    cr.newPath();
                    cr.arc(cx, cy, r, a, b);
                    cr.stroke();
                }
                fillCircle(cr, cx + r * Math.cos(top), cy + r * Math.sin(top), lw / 2, c0);
                fillCircle(cr, cx + r * Math.cos(end), cy + r * Math.sin(end), lw / 2, c1);
            }
        }

        // Pace marker: elapsed fraction of the window. Arc behind the dot = under pace.
        if (this._target !== null && this._pace !== null) {
            const a = top + clamp(this._pace, 0, 1) * TAU;
            fillCircle(cr, cx + r * Math.cos(a), cy + r * Math.sin(a), Math.max(1.5, lw * 0.2), paceColor);
        }
        cr.$dispose();
    }
});

// Slim horizontal meter (extra usage).
export const AuBar = GObject.registerClass({
    GTypeName: `AgentUsageBar_${UID}`,
}, class AuBar extends St.DrawingArea {
    _init({pct = 0, ...params} = {}) {
        super._init(params);
        this._pct = clamp(pct, 0, 100);
    }

    vfunc_repaint() {
        const cr = this.get_context();
        const [w, h] = this.get_surface_size();
        if (w <= 0 || h <= 0) {
            cr.$dispose();
            return;
        }
        const node = this.get_theme_node();
        const fg = rgba(node.get_foreground_color());
        const c0 = themeColor(node, '-au-ring-from', fg);
        const c1 = themeColor(node, '-au-ring-to', c0);
        cr.setSourceRGBA(...themeColor(node, '-au-ring-track', [1, 1, 1, 0.1]));
        pillPath(cr, 0, 0, w, h);
        cr.fill();
        if (this._pct > 0) {
            const fw = Math.max(h, w * this._pct / 100);
            const g = new Cairo.LinearGradient(0, 0, fw, 0);
            g.addColorStopRGBA(0, ...c0);
            g.addColorStopRGBA(1, ...c1);
            cr.setSource(g);
            pillPath(cr, 0, 0, fw, h);
            cr.fill();
        }
        cr.$dispose();
    }
});

// Today's worker timeline (midnight -> now) with accent uptime bar and incident markers.
export const AuTimeline = GObject.registerClass({
    GTypeName: `AgentUsageTimeline_${UID}`,
}, class AuTimeline extends St.DrawingArea {
    _init({start = 0, up = null, marks = [], ...params} = {}) {
        super._init(params);
        this._start = start;
        this._up = up;
        this._marks = marks;
        this._end = nowS();
    }

    tick(now = nowS()) {
        this._start = localMidnight(now);
        this._end = now;
        this.queue_repaint();
    }

    vfunc_repaint() {
        const cr = this.get_context();
        const [w, h] = this.get_surface_size();
        if (w <= 0 || h <= 0) {
            cr.$dispose();
            return;
        }
        const node = this.get_theme_node();
        const scale = St.ThemeContext.get_for_stage(global.stage).scale_factor;
        const span = Math.max(1, this._end - this._start);
        const r = 3 * scale;
        const usable = Math.max(1, w - 2 * r);
        const xOf = t => r + clamp((t - this._start) / span, 0, 1) * usable;
        const th = Math.max(2, Math.round(3 * scale));
        const y = (h - th) / 2;

        cr.setSourceRGBA(...themeColor(node, '-au-ring-track', [1, 1, 1, 0.1]));
        pillPath(cr, r, y, usable, th);
        cr.fill();
        if (this._up !== null) {
            const x0 = xOf(Math.max(this._up, this._start));
            const x1 = xOf(this._end);
            if (x1 - x0 >= 1) {
                const c0 = themeColor(node, '-au-ring-from', [1, 1, 1, 0.6]);
                const c1 = themeColor(node, '-au-ring-to', c0);
                const g = new Cairo.LinearGradient(x0, 0, x1, 0);
                g.addColorStopRGBA(0, c0[0], c0[1], c0[2], 0.55 * c0[3]);
                g.addColorStopRGBA(1, ...c1);
                cr.setSource(g);
                pillPath(cr, x0, y, Math.max(th, x1 - x0), th);
                cr.fill();
            }
        }
        const edge = themeColor(node, '-au-mark-edge', [0.1, 0.1, 0.12, 1]);
        const colors = {
            warn: themeColor(node, '-au-mark-warn', [0.96, 0.77, 0.33, 1]),
            bad: themeColor(node, '-au-mark-bad', [1, 0.42, 0.42, 1]),
        };
        for (const level of ['warn', 'bad']) {
            for (const m of this._marks) {
                if (m.level !== level || m.at < this._start)
                    continue;
                const x = xOf(m.at);
                fillCircle(cr, x, h / 2, r + scale, edge);
                fillCircle(cr, x, h / 2, r, colors[level]);
            }
        }
        cr.$dispose();
    }
});

// Indeterminate "updating" shimmer under the tabs.
export const AuProgress = GObject.registerClass({
    GTypeName: `AgentUsageProgress_${UID}`,
    Properties: {
        'phase': GObject.ParamSpec.double('phase', 'Phase', 'Shimmer position',
            GObject.ParamFlags.READWRITE, 0, 1, 0),
    },
}, class AuProgress extends St.DrawingArea {
    _init(params = {}) {
        super._init(params);
        this._phase = 0;
        this._running = false;
        this._static = false;
    }

    get phase() {
        return this._phase;
    }

    set phase(v) {
        this._phase = v;
        this.notify('phase');
        this.queue_repaint();
    }

    start() {
        if (this._running)
            return;
        this._running = true;
        this._static = !St.Settings.get().enable_animations;
        this.remove_transition('phase');
        this.phase = 0;
        if (!this._static) {
            this.ease_property('phase', 1, {
                duration: 1100, mode: Clutter.AnimationMode.EASE_IN_OUT_SINE, repeatCount: -1,
            });
        }
    }

    stop() {
        if (!this._running)
            return;
        this._running = false;
        this.remove_transition('phase');
        this.queue_repaint();
    }

    vfunc_repaint() {
        const cr = this.get_context();
        const [w, h] = this.get_surface_size();
        if (this._running && w > 0) {
            const c = themeColor(this.get_theme_node(), '-au-progress-color', [1, 1, 1, 0.8]);
            if (this._static) {
                cr.setSourceRGBA(c[0], c[1], c[2], 0.5 * c[3]);
                pillPath(cr, 0, 0, w, h);
                cr.fill();
            } else {
                const seg = w * 0.38;
                const x = -seg + (w + seg) * this._phase;
                const g = new Cairo.LinearGradient(x, 0, x + seg, 0);
                g.addColorStopRGBA(0, c[0], c[1], c[2], 0);
                g.addColorStopRGBA(0.5, ...c);
                g.addColorStopRGBA(1, c[0], c[1], c[2], 0);
                cr.setSource(g);
                pillPath(cr, 0, 0, w, h);
                cr.fill();
            }
        }
        cr.$dispose();
    }
});

// ---------------------------------------------------------------------------------------------
// Small actor helpers
// ---------------------------------------------------------------------------------------------

export const vbox = (style, props = {}) => new St.BoxLayout({
    orientation: Clutter.Orientation.VERTICAL, style_class: style ?? '', ...props,
});
export const hbox = (style, props = {}) => new St.BoxLayout({
    orientation: Clutter.Orientation.HORIZONTAL, style_class: style ?? '', ...props,
});
export const label = (text, style, props = {}) => new St.Label({
    text: text ?? '', style_class: style ?? '', y_align: ALIGN.CENTER, ...props,
});
export const blank = (style, props = {}) => new St.Widget({style_class: style ?? '', ...props});

export const setText = (lbl, s) => {
    if (lbl.text !== s)
        lbl.text = s;
};

export function wrapped(text, style, props = {}) {
    const l = label(text, style, {x_expand: true, ...props});
    l.clutter_text.line_wrap = true;
    l.clutter_text.line_wrap_mode = Pango.WrapMode.WORD_CHAR;
    l.clutter_text.ellipsize = Pango.EllipsizeMode.NONE;
    return l;
}

export function add(parent, ...kids) {
    for (const k of kids) {
        if (k)
            parent.add_child(k);
    }
    return parent;
}

export function setLevel(actor, level) {
    for (const l of LEVELS) {
        if (l !== level)
            actor.remove_style_class_name(`au-level-${l}`);
    }
    if (!actor.has_style_class_name(`au-level-${level}`))
        actor.add_style_class_name(`au-level-${level}`);
}

export function setClass(actor, cls, on) {
    if (on !== actor.has_style_class_name(cls)) {
        if (on)
            actor.add_style_class_name(cls);
        else
            actor.remove_style_class_name(cls);
    }
}

export function homogeneous(box) {
    if (box.layout_manager instanceof Clutter.BoxLayout)
        box.layout_manager.homogeneous = true;
    return box;
}

export function loadIcon(extensionPath, spec) {
    if (extensionPath) {
        const path = GLib.build_filenamev([extensionPath, 'icons', spec.iconFile]);
        if (GLib.file_test(path, GLib.FileTest.IS_REGULAR))
            return Gio.FileIcon.new(Gio.File.new_for_path(path));
    }
    return Gio.ThemedIcon.new_from_names(spec.fallbackIcons);
}
