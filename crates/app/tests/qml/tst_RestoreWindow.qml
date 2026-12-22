import QtQuick
import Hyperbox
import Hyperbox.Ui
import "../../../ui/tests/support"

// Close the real app window and recreate it over the same demo database and Qt settings.
Item {
    id: test
    readonly property bool busy: driver.busy
    property var window
    // The window that closed, until Qt has destroyed it (then null).
    property var closed: null
    property real account
    property int restoredWidth
    readonly property var shell: window?.contentItem.children[0]?.children.find(c => c.item?.compose)?.item ?? null
    Component { id: appWindow; Main {} }
    Component.onCompleted: window = appWindow.createObject(test)

    function check(value, message) {
        if (!value) console.error("FAIL: " + message)
    }
    function ready() {
        return test.window?.visible && test.shell?.mailboxChosen && test.shell.nav.accounts.length
    }
    // destroy() is deferred: the window and its Settings objects go at the next turn of the event
    // loop. QtCore Settings writes a change 500 ms later, or when its object goes, so a new window
    // made before the old one is gone reads the old values (and the test passed only by luck).
    function closeWindow() {
        test.closed = test.window
        test.window.close()
        test.window.destroy()
        test.window = null
    }
    function openWindow() {
        test.window = appWindow.createObject(test)
    }
    StepDriver {
        id: driver
        windows: test.window ? [test.window] : []
        interval: 50
        // The old test had no limit of its own: the capture's 15 s ended it.
        timeout: 15000
        steps: [
            { what: "the first window loads", until: () => test.ready(),
              then: () => {
                  const shell = test.shell
                  test.account = shell.nav.accounts[0].id
                  shell.go(test.account, "sent", "")
                  shell.setOpen(test.account, false)
                  shell.sidebarExpanded = false
                  shell.listPane.paneWidth = 367
                  shell.sidebarWidth = 304
                  test.restoredWidth = Math.max(test.window.minimumWidth, Math.min(1140, test.window.screen.width))
                  test.window.width = test.restoredWidth
                  test.window.height = 513
                  test.window.x = 23
                  test.window.y = 31
                  test.closeWindow()
              } },
            { what: "the old window is gone, a new one opens", until: () => test.closed === null, then: () => test.openWindow() },
            { what: "the window restores the folder, the sidebar, the list and the geometry", until: () => test.ready(),
              then: () => {
                  const shell = test.shell
                  check(shell.scope === test.account && shell.mailbox === "sent", "restore the account's Sent folder")
                  check(!shell.openAccounts[test.account] && !shell.sidebarExpanded, "keep both sidebar choices")
                  check(shell.listPane.paneWidth === 367, "restore the list width")
                  check(shell.sidebarWidth === 304, "restore the sidebar width")
                  shell.sidebarWidth = Theme.sidebarWidth
                  check(test.window.width === test.restoredWidth && test.window.height === 513, "restore the window size, got " + test.window.width + "x" + test.window.height
                        + ", expected " + test.restoredWidth + "x513")
                  check(test.window.x === 23 && test.window.y === 31, "restore the position on the test desktop")
                  // A desktop theme change runs the start path again.
                  test.window.width = test.restoredWidth - 40
                  test.window.followDesktop()
                  check(test.window.width === test.restoredWidth - 40, "a theme change keeps the window size, got " + test.window.width)
                  shell.go(test.account, "", "no-longer-on-server")
                  test.closeWindow()
              } },
            { what: "the old window is gone, a new one opens", until: () => test.closed === null, then: () => test.openWindow() },
            { what: "a missing folder returns to Inbox", until: () => test.ready(),
              then: () => {
                  const shell = test.shell
                  check(shell.scope === test.account && shell.mailbox === "inbox" && !shell.folder,
                        "a missing folder returns to Inbox in the same account")
                  test.window.showMaximized()
              } },
            { what: "the window is maximized", until: () => test.ready() && test.window.visibility === Window.Maximized,
              then: () => test.closeWindow() },
            { what: "the old window is gone, a new one opens", until: () => test.closed === null, then: () => test.openWindow() },
            { what: "the window restores maximized", until: () => test.ready(),
              then: () => {
                  check(test.window.visibility === Window.Maximized, "restore a maximized window")
                  test.window.keepInBackground()
              } },
            // Reopening from the background (shortcut/taskbar/notification, as instance.cpp does).
            { what: "a hidden maximized window comes back", until: () => !test.window.visible,
              then: () => {
                  test.window.openWindow()
                  test.window.visible = true
              } },
            { what: "the reopened window stays maximized", until: () => test.window.visible && test.window.visibility === Window.Maximized,
              then: () => {} },
            // Wait past savePlacementLater (150 ms) and close so placement is persisted and verified.
            { what: "the maximized state survives a restart after reopening",
              until: () => driver.waited >= 250,
              then: () => {
                  check(test.window.visibility === Window.Maximized,
                        "reopen a hidden maximized window maximized, got " + test.window.visibility)
                  test.closeWindow()
              } },
            { what: "the old window is gone, a new one opens", until: () => test.closed === null, then: () => test.openWindow() },
            { what: "the window still restores maximized after reopen-and-restart", until: () => test.ready(),
              then: () => {
                  check(test.window.visibility === Window.Maximized,
                        "keep maximized saved after reopening from background, got " + test.window.visibility)
                  // Reopening from the tray (`bringToFront`) also preserves maximized.
                  test.window.keepInBackground()
              } },
            { what: "the tray reopens a hidden maximized window", until: () => !test.window.visible,
              then: () => test.window.bringToFront() },
            { what: "the tray-reopened window stays maximized", until: () => test.window.visible && test.window.visibility === Window.Maximized,
              then: () => test.window.showNormal() },
            { what: "a normal window goes to the background", until: () => test.window.visibility === Window.Windowed,
              then: () => test.window.keepInBackground() },
            { what: "a hidden normal window comes back", until: () => !test.window.visible,
              then: () => {
                  test.window.openWindow()
                  test.window.visible = true
              } },
            { what: "the hidden normal window opens in the normal state", until: () => test.window.visible,
              then: () => check(test.window.visibility === Window.Windowed,
                                "reopen a hidden normal window in the normal state, got " + test.window.visibility) },
        ]
    }
}
