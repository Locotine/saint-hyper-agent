"""A small app for the live test of linux_access.rs. It writes down what happens to it.

Usage: linux_access_probe.py gtk|qt|screen <log file>
"""

import sys

toolkit, log_path = sys.argv[1:]
log_file = open(log_path, "a", buffering=1)


def log(*words):
    print(*words, file=log_file)


def gtk():
    import gi

    gi.require_version("Gtk", "3.0")
    from gi.repository import Gtk

    window = Gtk.Window(title="Saint probe gtk")
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    window.add(box)

    def add(widget, name=None):
        if name:
            widget.get_accessible().set_name(name)
        box.add(widget)
        return widget

    save = add(Gtk.Button(label="Save"))
    save.connect("clicked", lambda *_: (log("save"), save.set_label("Delete")))
    add(Gtk.Button(label="Locked")).set_sensitive(False)
    add(Gtk.CheckButton(label="Remember")).connect("toggled", lambda w: log("remember", w.get_active()))
    add(Gtk.Entry(), "Title").connect("changed", lambda w: log("title", w.get_text()))
    secret = add(Gtk.Entry(visibility=False), "Password")
    secret.set_text("hunter2")
    secret.connect("changed", lambda *_: log("password"))
    volume = add(Gtk.SpinButton.new_with_range(0, 100, 1), "Volume")
    volume.connect("value-changed", lambda w: log("volume", w.get_value_as_int()))

    def question():
        dialog = Gtk.MessageDialog(transient_for=window, modal=True, text="Sure?")
        dialog.set_title("Question")
        dialog.add_button("Yes", 1)
        return dialog

    def ask(*_):
        dialog = question()
        dialog.connect("response", lambda *_: (log("answer"), dialog.destroy()))
        dialog.show_all()

    def ask_and_wait(*_):
        log("waiting")
        question().run()

    add(Gtk.Button(label="Ask")).connect("clicked", ask)
    add(Gtk.Button(label="Ask and wait")).connect("clicked", ask_and_wait)
    hidden = add(Gtk.Button(label="Hidden"))
    window.show_all()
    hidden.hide()
    Gtk.main()


def qt():
    from PyQt6.QtWidgets import (
        QApplication,
        QCheckBox,
        QComboBox,
        QLineEdit,
        QMainWindow,
        QPushButton,
        QVBoxLayout,
        QWidget,
    )

    app = QApplication([])
    window = QMainWindow()
    window.setWindowTitle("Saint probe qt")
    content = QWidget()
    window.setCentralWidget(content)
    layout = QVBoxLayout(content)
    save = QPushButton("Save")
    save.clicked.connect(lambda: (log("save"), save.setText("Delete")))
    remember = QCheckBox("Remember")
    remember.toggled.connect(lambda on: log("remember", on))
    title = QLineEdit()
    title.setAccessibleName("Title")
    title.textChanged.connect(lambda text: log("title", text))
    secret = QLineEdit("hunter2")
    secret.setEchoMode(QLineEdit.EchoMode.Password)
    secret.setAccessibleName("Password")
    secret.textChanged.connect(lambda *_: log("password"))
    colour = QComboBox()
    colour.addItems(["Red", "Blue"])
    colour.currentTextChanged.connect(lambda text: log("colour", text))
    for widget in (save, remember, title, secret, colour):
        layout.addWidget(widget)
    menu = window.menuBar().addMenu("File")
    menu.addAction("Export").triggered.connect(lambda: log("export"))
    window.show()
    app.exec()


def screen():
    """Fills the screen, so that a place in it is a place on the screen."""
    from PyQt6.QtWidgets import QApplication, QComboBox, QLineEdit, QWidget

    class Screen(QWidget):
        def at(self, what, event):
            place = event.position()
            button = event.button().name.removesuffix("Button").lower()
            log(what, button, round(place.x()), round(place.y()))

        def mousePressEvent(self, event):
            self.at("press", event)

        def mouseReleaseEvent(self, event):
            self.at("release", event)

        def mouseDoubleClickEvent(self, event):
            self.at("double", event)

        def wheelEvent(self, event):
            log("wheel", event.angleDelta().x(), event.angleDelta().y())

    app = QApplication([])
    window = Screen()
    window.setWindowTitle("Saint probe screen")
    title = QLineEdit(window)
    title.setAccessibleName("Title")
    title.textChanged.connect(lambda text: log("title", text))
    secret = QLineEdit(window)
    secret.setEchoMode(QLineEdit.EchoMode.Password)
    secret.setAccessibleName("Password")
    secret.textChanged.connect(lambda *_: log("password"))
    colour = QComboBox(window)
    colour.addItems(["Red", "Blue"])
    colour.currentTextChanged.connect(lambda text: log("colour", text))
    for row, widget in enumerate((title, secret, colour)):
        widget.setGeometry(100, 40 + 60 * row, 300, 40)
    # Without a window manager nothing makes a window as large as the screen.
    window.setGeometry(app.primaryScreen().geometry())
    window.showFullScreen()
    app.exec()


{"gtk": gtk, "qt": qt, "screen": screen}[toolkit]()
