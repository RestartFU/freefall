import Cairo from 'cairo';
import Gio from 'gi://Gio';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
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
    <method name="Clear"/>
  </interface>
</node>`;

export default class FreefallOverlayExtension extends Extension {
    enable() {
        this._surface = null;
        this._area = new St.DrawingArea({
            reactive: false,
            visible: false,
        });
        this._area.connect('repaint', area => {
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
        });
        this._applyPrimaryGeometry();
        Main.uiGroup.add_child(this._area);

        this._dbus = Gio.DBusExportedObject.wrapJSObject(DBUS_IFACE, this);
        this._dbus.export(Gio.DBus.session, DBUS_PATH);
    }

    disable() {
        if (this._dbus) {
            this._dbus.flush();
            this._dbus.unexport();
            this._dbus = null;
        }
        this._surface = null;
        if (this._area) {
            Main.uiGroup.remove_child(this._area);
            this._area.destroy();
            this._area = null;
        }
    }

    _applyPrimaryGeometry() {
        const monitor = Main.layoutManager.primaryMonitor;
        if (monitor && this._area) {
            this._area.set_position(monitor.x, monitor.y);
            this._area.set_size(monitor.width, monitor.height);
        }
    }

    Version() {
        return 1;
    }

    SetMonitor(x, y, width, height) {
        if (!this._area)
            return;
        if (width > 0 && height > 0) {
            this._area.set_position(x, y);
            this._area.set_size(width, height);
        } else {
            this._applyPrimaryGeometry();
        }
    }

    SetPng(path) {
        if (!this._area)
            return;
        const surface = Cairo.ImageSurface.createFromPNG(path);
        const status = typeof surface.status === 'function' ? surface.status() : surface.status;
        if (status !== undefined && status !== Cairo.Status.SUCCESS)
            throw new Error(`Cairo PNG load failed: ${status}`);
        this._surface = surface;
        this._area.show();
        this._area.queue_repaint();
    }

    Clear() {
        this._surface = null;
        if (this._area) {
            this._area.hide();
            this._area.queue_repaint();
        }
    }
}
