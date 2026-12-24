# Records the README GIF: vhs demo/demo.tape (run from the repository root, after
# `cargo build --release`). Needs vhs, ttyd and ffmpeg. With a snap ffmpeg, which cannot read
# /tmp, point TMPDIR at a visible folder inside $HOME first.
Output demo/stalldeck.gif
Set Shell "bash"
Set FontSize 14
Set Width 1360
Set Height 640
Set Padding 14
Set Framerate 24
Set Theme "Catppuccin Mocha"
Set TypingSpeed 60ms

Hide
Type "./demo/run.sh" Enter
Sleep 3s
Show

# Three agents at work; the sidebar fills with context, cost and status.
Sleep 4s

# Look at "web" while "api" stops to ask for a permission: its entry turns amber.
Ctrl+]
Type "2"
Sleep 8.5s

# Jump to it and approve.
Ctrl+]
Type "1"
Sleep 2s
Enter
Sleep 3s

# Everything at once.
Ctrl+]
Type "z"
Sleep 7s
Ctrl+]
Type "z"
Sleep 1s

# Open a new pane, then the help.
Ctrl+]
Type "n"
Sleep 2s
Escape
Ctrl+]
Type "?"
Sleep 3s
Escape
Sleep 1s

# Leave the deck, unseen: demo/run.sh then ends the daemon of the demo, which would outlive the recording.
Hide
Ctrl+]
Type "q"
Sleep 3s
