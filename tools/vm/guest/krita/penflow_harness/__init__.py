"""Penflow test harness for Krita (test VM only).

Once Krita has a main window: open a blank white 2560x1440 document,
maximize, switch to canvas-only + fit. Poll C:\\penflow\\krita-cmd.txt every
200 ms. Commands (one line):

    export <path.png>   export the canvas, then write <path.png>.done
    clear               replace the document with a fresh blank one

Progress and errors go to C:\\penflow\\krita-harness.log. Strokes are counted
by the host-side runner from the exported PNG.
"""
import os
import time
import traceback

from krita import Extension, InfoObject, Krita, ManagedColor
from PyQt5.QtCore import QEvent, QObject, QTimer
from PyQt5.QtWidgets import QApplication

# The VM uses C:\penflow; on a real machine the runner points this at a
# scratch folder so nothing is written outside it.
HARNESS_DIR = os.environ.get("PENFLOW_HARNESS_DIR", r"C:\penflow")
CMD = os.path.join(HARNESS_DIR, "krita-cmd.txt")
LOG = os.path.join(HARNESS_DIR, "krita-harness.log")
W, H = 2560, 1440


def log(msg):
    try:
        with open(LOG, "a", encoding="utf-8") as f:
            f.write(time.strftime("%H:%M:%S ") + msg + "\n")
    except OSError:
        pass


# Input events Krita receives, counted at the top-level window only (each
# event is delivered once there; widget-level copies would double count).
COUNTED = {
    QEvent.TabletPress: "tablet_press",
    QEvent.TabletMove: "tablet_move",
    QEvent.TabletRelease: "tablet_release",
    QEvent.TabletEnterProximity: "prox_enter",
    QEvent.TabletLeaveProximity: "prox_leave",
    QEvent.MouseButtonPress: "mouse_press",
    QEvent.MouseButtonRelease: "mouse_release",
    QEvent.MouseMove: "mouse_move",
}


class InputCounter(QObject):
    def __init__(self):
        super().__init__()
        self.counts = {}

    def eventFilter(self, obj, ev):
        name = COUNTED.get(ev.type())
        if name is not None and (obj.isWindowType() or ev.type() in (
                QEvent.TabletEnterProximity, QEvent.TabletLeaveProximity)):
            self.counts[name] = self.counts.get(name, 0) + 1
        # Tablet events may go straight to a widget (Krita's own Windows
        # Ink / WinTab handling), so also count them on any object: a
        # non-zero any_tablet_* means Krita saw real pen input, not just
        # Windows' mouse emulation.
        if name is not None and name.startswith("tablet_"):
            key = "any_" + name
            self.counts[key] = self.counts.get(key, 0) + 1
        return False

    def take(self):
        c, self.counts = self.counts, {}
        return " ".join("%s=%d" % kv for kv in sorted(c.items())) or "none"


class PenflowHarness(Extension):
    def __init__(self, parent):
        super().__init__(parent)
        self.doc = None
        self.timer = None
        self.counter = InputCounter()

    def setup(self):
        log("setup")
        QApplication.instance().installEventFilter(self.counter)
        self.timer = QTimer()
        self.timer.timeout.connect(self.poll)
        self.timer.start(200)
        QTimer.singleShot(2000, self.ensure_doc)

    def createActions(self, window):
        pass

    def window(self):
        app = Krita.instance()
        return app.activeWindow() or (app.windows()[0] if app.windows() else None)

    def ensure_doc(self):
        try:
            if self.doc is not None:
                return
            win = self.window()
            if win is None:
                QTimer.singleShot(1000, self.ensure_doc)
                return
            self.new_doc()
        except Exception:
            log("ensure_doc failed:\n" + traceback.format_exc())
            QTimer.singleShot(1000, self.ensure_doc)

    def new_doc(self):
        app = Krita.instance()
        if self.doc is not None:
            self.doc.setModified(False)
            self.doc.close()
            self.doc = None
        doc = app.createDocument(W, H, "penflow", "RGBA", "U8", "", 72.0)
        win = self.window()
        win.addView(doc)
        win.qwindow().showMaximized()
        view = win.activeView()
        if view is not None:
            # A preset whose size follows pressure, so an export shows
            # whether Krita got real pen pressure (pressure-ramp.json).
            wanted = os.environ.get("PENFLOW_KRITA_PRESET", "b) Basic-5 Size")
            presets = app.resources("preset")
            if wanted in presets:
                view.setCurrentBrushPreset(presets[wanted])
            try:
                log("brush preset: %s" % view.currentBrushPreset().name())
            except Exception:
                log("brush preset: unknown")
            # Known tool state for every run: black, 12 px, full opacity,
            # not erasing (a replayed trace with barrel bindings can leave
            # Krita in eraser mode or with a huge brush).
            black = ManagedColor("RGBA", "U8", "")
            black.setComponents([0.0, 0.0, 0.0, 1.0])
            view.setForeGroundColor(black)
            for name, arg in (("setBrushSize", 12.0), ("setPaintingOpacity", 1.0)):
                fn = getattr(view, name, None)
                if fn is not None:
                    fn(arg)
        eraser = app.action("erase_action")
        if eraser is not None and eraser.isChecked():
            eraser.trigger()
        # Canvas-only + fit: the canvas then covers the screen, so every pen
        # stroke lands on it.
        # view_show_canvas_only is a toggle: only switch it on.
        canvas_only = app.action("view_show_canvas_only")
        if canvas_only is not None and not canvas_only.isChecked():
            QTimer.singleShot(1500, canvas_only.trigger)
        fit = app.action("zoom_to_fit")
        if fit is not None:
            QTimer.singleShot(1700, fit.trigger)
        self.doc = doc
        log("document ready")

    def poll(self):
        if not os.path.exists(CMD):
            return
        try:
            with open(CMD, encoding="utf-8-sig") as f:
                line = f.read().strip()
            os.remove(CMD)
        except OSError:
            return
        try:
            log("command: " + line)
            if line.startswith("export "):
                path = line[len("export "):].strip()
                if self.doc is None:
                    self.new_doc()
                self.doc.refreshProjection()
                self.doc.waitForDone()
                self.doc.setBatchmode(True)
                ok = self.doc.exportImage(path, InfoObject())
                with open(path + ".done", "w") as f:
                    f.write("ok" if ok else "export returned false")
                log("exported %s ok=%s" % (path, ok))
                log("input since last clear: " + self.counter.take())
            elif line == "clear":
                self.new_doc()
                self.counter.take()
        except Exception:
            log("command failed:\n" + traceback.format_exc())


Krita.instance().addExtension(PenflowHarness(Krita.instance()))
