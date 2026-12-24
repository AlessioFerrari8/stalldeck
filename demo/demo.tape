# Records the README GIF: vhs demo/demo.tape (run from the repository root, after
# `cargo build --release`). Needs vhs, ttyd and ffmpeg. With a snap ffmpeg, which cannot read
# /tmp, point TMPDIR at a visible folder inside $HOME first.
Output demo/stalldeck.gif
Set Shell "bash"
Set FontSize 14
Set Width 1360
Set Height 720
Set Padding 14
Set Framerate 20
Set Theme "Catppuccin Mocha"
Set TypingSpeed 60ms

Hide
Type "./demo/run.sh" Enter
Wait+Screen@180s /New agent/
Sleep 1s
Show

# Three agents at work: the list shows what each one is doing.
Sleep 4s

# Look at "web" while "api" stops to ask for a permission: its entry turns amber.
# (vhs cannot press Alt with a digit, so the prefix picks the second agent.)
Ctrl+]
Type "2"
Sleep 8.5s

# Jump to it and approve.
Alt+j
Sleep 2s
Enter
Sleep 3s

# Everything at once.
Alt+z
Sleep 6s
Alt+z
Sleep 1s

# A new agent, then the help.
Alt+n
Sleep 2s
Escape
Sleep 500ms
Alt+h
Sleep 3s
Escape
Sleep 1s

# Leave the deck, unseen: demo/run.sh then ends the daemon of the demo, which would outlive the recording.
Hide
Alt+q
Sleep 3s
