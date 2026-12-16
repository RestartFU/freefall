// GNOME Shell loads this file once per login. The overlay lives in its own file, named
// after its contents, so an updated one loads when the extension is turned off and on.
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

export default class FreefallOverlayExtension extends Extension {
    enable() {
        this._enabled = true;
        this._load().catch(e => console.error(`Freefall overlay: ${e.message}\n${e.stack}`));
    }

    async _load() {
        const [, bytes] = this.dir.get_child('current').load_contents(null);
        const name = new TextDecoder().decode(bytes).trim();
        if (!/^overlay[\w-]*\.js$/.test(name))
            throw new Error(`Unexpected overlay file ${name}`);
        const {Overlay} = await import(this.dir.get_child(name).get_uri());
        if (this._enabled && !this._overlay)
            this._overlay = new Overlay();
    }

    disable() {
        this._enabled = false;
        this._overlay?.destroy();
        this._overlay = null;
    }
}
