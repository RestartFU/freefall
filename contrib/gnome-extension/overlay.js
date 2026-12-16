// The overlay itself. extension.js loads this file, so a new version can be picked up
// by turning the extension off and on instead of logging out.
import Cairo from 'cairo';
import Clutter from 'gi://Clutter';
import Cogl from 'gi://Cogl';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Pango from 'gi://Pango';
import Shell from 'gi://Shell';
import St from 'gi://St';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const DBUS_PATH = '/org/freefall/Overlay';
const DBUS_IFACE = `
<node>
  <interface name="org.freefall.Overlay">
    <method name="Version">
      <arg type="u" direction="out" name="version"/>
    </method>
    <method name="SetMonitor">
      <arg type="i" direction="in" name="x"/>
      <arg type="i" direction="in" name="y"/>
      <arg type="i" direction="in" name="width"/>
      <arg type="i" direction="in" name="height"/>
    </method>
    <method name="SetPng">
      <arg type="s" direction="in" name="path"/>
    </method>
    <method name="ShowPanel">
      <arg type="s" direction="in" name="text"/>
      <arg type="s" direction="in" name="tone"/>
    </method>
    <method name="Voice">
      <arg type="d" direction="in" name="level"/>
    </method>
    <method name="Clear"/>
  </interface>
</node>`;

const ORB = 48;
// The glow needs room around the sphere.
const ORB_AREA = 68;
const PANEL_TEXT_WIDTH = 560;
// Hide the sphere when levels stop arriving, for example after a crash.
const VOICE_TIMEOUT_MS = 700;

const ORB_DECLARATIONS = `
uniform float time;
uniform float level;
uniform float radius;

float orb_light(vec2 p, vec2 at, float tightness) {
    vec2 d = p - at;
    return exp(-dot(d, d) * tightness);
}
`;

const ORB_CODE = `
vec2 p = cogl_tex_coord_in[0].xy * 2.0 - 1.0;
float angle = atan(p.y, p.x);
float wobble = sin(angle * 3.0 + time * 2.3) * 0.5 + sin(angle * 2.0 - time * 1.7) * 0.5;
float r = radius * (0.90 + 0.10 * level + wobble * (0.012 + 0.035 * level));
float d = length(p);
vec2 q = p / r;
float inside = clamp((r - d) / 0.035, 0.0, 1.0);
vec3 n = vec3(q, sqrt(max(0.0, 1.0 - dot(q, q))));

// Soft lights drift inside a deep blue glass ball and swell with the voice.
float t = time * 0.9;
vec2 bend = q + 0.16 * vec2(sin(q.y * 3.1 + t * 1.1), cos(q.x * 2.7 - t * 0.9));
vec3 color = mix(vec3(0.03, 0.22, 0.95), vec3(0.01, 0.05, 0.42), smoothstep(-0.8, 0.9, q.y));
color += vec3(0.00, 0.42, 1.00) * orb_light(bend, 0.46 * vec2(cos(t), sin(t * 0.8)), 3.2) * (0.85 + 0.5 * level);
color += vec3(0.16, 0.80, 1.00) * orb_light(bend, 0.50 * vec2(sin(t * 0.7 + 2.0), cos(t * 0.9 + 1.0)), 5.0) * (0.70 + 0.6 * level);
color += vec3(0.34, 0.26, 1.00) * orb_light(bend, 0.52 * vec2(cos(t * 0.6 + 4.0), sin(t * 1.1 + 3.0)), 4.2) * 0.55;
color += vec3(0.75, 0.95, 1.00) * orb_light(bend, 0.30 * vec2(sin(t * 1.3), cos(t * 0.7 + 2.5)), 11.0) * (0.30 + 0.75 * level);

// A bright edge and a reflection from above make it read as glass.
color += vec3(0.16, 0.50, 1.00) * pow(1.0 - n.z, 2.4) * 0.60;
vec2 spot = (q - vec2(0.0, -0.66)) * vec2(1.0, 2.1);
color += vec3(0.85, 0.95, 1.0) * exp(-dot(spot, spot) * 5.5) * 0.34;
color = 1.0 - exp(-color * 1.35);

float halo = exp(-max(0.0, d - r) * 9.0) * (0.22 + 0.45 * level) * smoothstep(1.0, 0.82, d);
vec3 glow = vec3(0.10, 0.45, 1.0);
float alpha = max(inside, halo);
vec3 rgb = mix(glow * halo, color, inside);
cogl_color_out = vec4(rgb, alpha) * cogl_color_in.a;
`;

const OrbEffect = GObject.registerClass(
class FreefallOrbEffect extends Shell.GLSLEffect {
    vfunc_build_pipeline() {
        const hook = Shell.SnippetHook ?? Cogl.SnippetHook;
        this.add_glsl_snippet(hook.FRAGMENT, ORB_DECLARATIONS, ORB_CODE, true);
    }
});

const TONES = {
    info: null,
    warning: '#ffb340',
    error: '#ff5c57',
};

export class Overlay {
    constructor() {
        this._surface = null;
        this._monitor = null;
        this._level = 0;
        this._target = 0;
        this._listening = false;
        this._text = '';

        this._area = new St.DrawingArea({reactive: false, visible: false});
        this._area.connect('repaint', area => this._repaint(area));
        Main.uiGroup.add_child(this._area);

        this._buildPanel();
        this._placeArea();
        this._monitorsId = Main.layoutManager.connect('monitors-changed', () => {
            this._placeArea();
            this._placePanel();
        });

        this._dbus = Gio.DBusExportedObject.wrapJSObject(DBUS_IFACE, this);
        this._dbus.export(Gio.DBus.session, DBUS_PATH);
    }

    destroy() {
        this._dbus.flush();
        this._dbus.unexport();
        Main.layoutManager.disconnect(this._monitorsId);
        this._forgetClient();
        this._stopVoice();
        this._timeline.stop();
        this._panel.destroy();
        this._area.destroy();
        this._surface = null;
    }

    _buildPanel() {
        this._panel = new St.BoxLayout({
            reactive: false,
            visible: false,
            opacity: 0,
            style: `
                background-color: rgba(24, 24, 28, 0.94);
                border: 1px solid rgba(255, 255, 255, 0.13);
                border-radius: 34px;
                box-shadow: 0 10px 34px 0 rgba(0, 0, 0, 0.42);
            `,
        });

        this._orbEffect = new OrbEffect();
        this._orb = new St.Widget({
            width: ORB_AREA,
            height: ORB_AREA,
            y_align: Clutter.ActorAlign.CENTER,
            visible: false,
            // The effect paints over this. It only has to exist for the effect to run.
            style: 'background-color: white;',
        });
        this._orb.add_effect(this._orbEffect);
        this._orb.set_pivot_point(0.5, 0.5);
        this._panel.add_child(this._orb);

        this._dot = new St.Widget({
            width: 8,
            height: 8,
            y_align: Clutter.ActorAlign.CENTER,
            visible: false,
        });
        this._panel.add_child(this._dot);

        this._label = new St.Label({
            visible: false,
            y_align: Clutter.ActorAlign.CENTER,
        });
        const text = this._label.clutter_text;
        text.line_wrap = true;
        text.line_wrap_mode = Pango.WrapMode.WORD_CHAR;
        text.ellipsize = Pango.EllipsizeMode.NONE;
        this._panel.add_child(this._label);
        Main.uiGroup.add_child(this._panel);
        this._panel.connect('notify::width', () => this._placePanel());

        this._timeline = new Clutter.Timeline({
            actor: this._orb,
            duration: 1000,
            repeat_count: -1,
        });
        this._clock = 0;
        this._timeline.connect('new-frame', () => this._animate());
    }

    _animate() {
        const delta = Math.min(this._timeline.get_delta(), 100) / 1000;
        // Rise quickly with the voice and settle slowly.
        const rate = this._target > this._level ? 14 : 5;
        this._level += (this._target - this._level) * Math.min(1, delta * rate);
        this._clock += delta * (1 + 2.2 * this._level);
        this._updateOrb();
    }

    _updateOrb() {
        const set = (name, value) => this._orbEffect.set_uniform_float(
            this._orbEffect.get_uniform_location(name), 1, [value]);
        set('time', this._clock);
        set('level', this._level);
        set('radius', ORB / ORB_AREA);
        this._orbEffect.queue_repaint();
    }

    _bounds() {
        const {x, y, width, height} = this._monitor ?? Main.layoutManager.primaryMonitor ??
            {x: 0, y: 0, width: 0, height: 0};
        return {x, y, width, height};
    }

    _placeArea() {
        const {x, y, width, height} = this._bounds();
        this._area.set_position(x, y);
        this._area.set_size(width, height);
    }

    _placePanel() {
        const {x, y, width} = this._bounds();
        const bar = Main.layoutManager.panelBox;
        const below = bar.visible && bar.y === y && bar.x < x + width && bar.x + bar.width > x
            ? bar.height : 0;
        this._panel.set_position(
            Math.round(x + (width - this._panel.width) / 2),
            Math.round(y + below + 12));
    }

    _refreshPanel() {
        const visible = this._listening || this._text !== '';
        const showDot = !this._listening && this._text !== '' && this._accent !== null;
        if (visible) {
            this._orb.visible = this._listening;
            this._dot.visible = showDot;
            this._label.visible = this._text !== '';
            const hasText = this._text !== '';
            const scale = St.ThemeContext.get_for_stage(global.stage).scale_factor;
            this._label.set_style(`
                color: #f5f5f7;
                font-size: 16px;
                font-weight: 500;
                padding: ${hasText ? '14px 24px 15px' : '0'};
                padding-left: ${this._listening ? 4 : showDot ? 11 : 24}px;
            `);
            this._dot.set_style(`
                background-color: ${this._accent ?? 'transparent'};
                border-radius: 4px;
                margin-left: 22px;
            `);
            this._orb.set_style(`background-color: white; margin: 0 ${hasText ? 2 : 0}px;`);
            // Measure without wrapping, then cap the width.
            this._label.clutter_text.line_wrap = false;
            this._label.set_size(-1, -1);
            const natural = this._label.get_preferred_width(-1)[1];
            const limit = Math.min(PANEL_TEXT_WIDTH * scale, this._bounds().width * 0.7);
            this._label.clutter_text.line_wrap = true;
            const width = Math.ceil(Math.min(natural, limit));
            this._label.set_size(width, Math.ceil(this._label.get_preferred_height(width)[1]));
        }
        if (visible === this._shown) {
            this._placePanel();
            return;
        }
        this._shown = visible;
        this._panel.remove_all_transitions();
        if (visible) {
            if (!this._panel.visible) {
                this._panel.opacity = 0;
                this._panel.translation_y = -14;
            }
            this._panel.show();
            Main.uiGroup.set_child_above_sibling(this._panel, null);
            this._placePanel();
            this._panel.ease({
                opacity: 255,
                translation_y: 0,
                duration: 260,
                mode: Clutter.AnimationMode.EASE_OUT_CUBIC,
            });
        } else {
            this._panel.ease({
                opacity: 0,
                translation_y: -10,
                duration: 200,
                mode: Clutter.AnimationMode.EASE_IN_CUBIC,
                onComplete: () => {
                    this._panel.hide();
                    this._orb.hide();
                    this._timeline.stop();
                },
            });
        }
    }

    _repaint(area) {
        const cr = area.get_context();
        try {
            cr.setOperator(Cairo.Operator.CLEAR);
            cr.paint();
            if (this._surface) {
                const [aw, ah] = area.get_surface_size();
                const sw = this._surface.getWidth();
                const sh = this._surface.getHeight();
                if (sw > 0 && sh > 0 && aw > 0 && ah > 0) {
                    cr.setOperator(Cairo.Operator.OVER);
                    cr.scale(aw / sw, ah / sh);
                    cr.setSourceSurface(this._surface, 0, 0);
                    cr.paint();
                }
            }
        } finally {
            cr.$dispose();
        }
    }

    // Clears everything when the app that drew it goes away without saying so.
    _rememberClient(sender) {
        if (this._client === sender)
            return;
        this._forgetClient();
        this._client = sender;
        this._watchId = Gio.bus_watch_name(Gio.BusType.SESSION, sender,
            Gio.BusNameWatcherFlags.NONE, null, () => {
                this._forgetClient();
                this.Clear();
            });
    }

    _forgetClient() {
        if (this._watchId)
            Gio.bus_unwatch_name(this._watchId);
        this._watchId = 0;
        this._client = null;
    }

    _stopVoice() {
        if (this._voiceId)
            GLib.source_remove(this._voiceId);
        this._voiceId = 0;
        this._listening = false;
        this._target = 0;
    }

    Version() {
        return 2;
    }

    SetMonitorAsync([x, y, width, height], invocation) {
        this._rememberClient(invocation.get_sender());
        this._monitor = width > 0 && height > 0 ? {x, y, width, height} : null;
        this._placeArea();
        this._placePanel();
        invocation.return_value(null);
    }

    SetPng(path) {
        const surface = Cairo.ImageSurface.createFromPNG(path);
        const status = typeof surface.status === 'function' ? surface.status() : surface.status;
        if (status !== undefined && status !== Cairo.Status.SUCCESS)
            throw new Error(`Cairo PNG load failed: ${status}`);
        this._surface = surface;
        this._area.show();
        this._area.queue_repaint();
    }

    // An empty text hides the message.
    ShowPanel(text, tone) {
        const changed = text !== this._text;
        this._text = text;
        if (text !== '') {
            this._accent = TONES[tone] ?? null;
            this._label.text = text;
            if (changed && this._shown) {
                this._label.remove_all_transitions();
                this._label.opacity = 0;
                this._label.ease({
                    opacity: 255,
                    duration: 220,
                    mode: Clutter.AnimationMode.EASE_OUT_QUAD,
                });
            } else {
                this._label.opacity = 255;
            }
        }
        this._refreshPanel();
    }

    // Loudness from 0 to 1 while the user speaks, and a negative value when they stop.
    Voice(level) {
        if (level < 0) {
            this._stopVoice();
            this._refreshPanel();
            return;
        }
        this._target = Math.min(1, level);
        if (this._voiceId)
            GLib.source_remove(this._voiceId);
        this._voiceId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, VOICE_TIMEOUT_MS, () => {
            this._voiceId = 0;
            this.Voice(-1);
            return GLib.SOURCE_REMOVE;
        });
        if (!this._listening) {
            this._listening = true;
            this._level = 0;
            this._updateOrb();
            this._timeline.start();
            this._refreshPanel();
            this._orb.remove_all_transitions();
            this._orb.set_scale(0.5, 0.5);
            this._orb.ease({
                scale_x: 1,
                scale_y: 1,
                duration: 420,
                mode: Clutter.AnimationMode.EASE_OUT_BACK,
            });
        }
    }

    Clear() {
        this._surface = null;
        this._area.hide();
        this._area.queue_repaint();
        this._text = '';
        this._stopVoice();
        this._refreshPanel();
    }
}
