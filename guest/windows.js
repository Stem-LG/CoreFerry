// CoreFerry guest window watcher (prototype).
// Runs inside macOS via `osascript -l JavaScript` and prints one JSON line to stdout whenever the
// on-screen windows change: {"wins": [{id, pid, app, layer, x, y, w, h}, ...] in front-to-back
// order, "hidden": [id, ...]}, where hidden are APP's normal windows that are not on screen
// (minimized, or on another Space). The host prepends `const APP = "<name>";`.
// Layer 0 is ordinary app windows; menus, pop-overs and tooltips sit on higher layers and belong
// to the app's process too, so the host can show them as popups of the app's window.
// Window geometry needs no TCC permission; titles would need Screen Recording, so they're omitted.
ObjC.import('CoreGraphics');
ObjC.import('Foundation');

const out = $.NSFileHandle.fileHandleWithStandardOutput;
const opts = $.kCGWindowListOptionOnScreenOnly | $.kCGWindowListExcludeDesktopElements;
// System-owned overlays that are never part of an app's UI.
const SYSTEM = new Set(['Window Server', 'Dock', 'Control Center', 'Notification Center', 'Spotlight']);
let last = '';

for (;;) {
  const list = ObjC.deepUnwrap(ObjC.castRefToObject(
    $.CGWindowListCopyWindowInfo(opts, $.kCGNullWindowID))) || [];
  const wins = list
    .filter(w => w.kCGWindowLayer >= 0 && w.kCGWindowAlpha > 0 && !SYSTEM.has(w.kCGWindowOwnerName) &&
                 w.kCGWindowBounds.Width > 4 && w.kCGWindowBounds.Height > 4)
    .map(w => ({
      id: w.kCGWindowNumber, pid: w.kCGWindowOwnerPID, app: w.kCGWindowOwnerName,
      layer: w.kCGWindowLayer,
      x: Math.round(w.kCGWindowBounds.X), y: Math.round(w.kCGWindowBounds.Y),
      w: Math.round(w.kCGWindowBounds.Width), h: Math.round(w.kCGWindowBounds.Height),
    }));
  const all = ObjC.deepUnwrap(ObjC.castRefToObject(
    $.CGWindowListCopyWindowInfo($.kCGWindowListOptionAll, $.kCGNullWindowID))) || [];
  const hidden = all
    .filter(w => w.kCGWindowOwnerName === APP && w.kCGWindowLayer === 0 && !w.kCGWindowIsOnscreen &&
                 w.kCGWindowBounds.Width > 40 && w.kCGWindowBounds.Height > 40)
    .map(w => w.kCGWindowNumber);
  const line = JSON.stringify({ wins, hidden });
  if (line !== last) {
    out.writeData($(line + '\n').dataUsingEncoding($.NSUTF8StringEncoding));
    last = line;
  }
  delay(0.03);
}
