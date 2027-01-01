M4DX: DirectX 12 games in CrossOver and Sikarugir through Apple's Metal 4
=========================================================================

TEST VERSION. Only a few games have been tried so far, and some have problems.
Use a bottle you can spare, or keep a copy of it.

You need
- a Mac with Apple silicon and macOS 26 or later
- CrossOver 26, or a Sikarugir app (free) with a Wine 11 engine
- Apple's Metal Shader Converter: https://developer.apple.com/metal/shader-converter/

Turn it on
1. In CrossOver, choose your bottle, then Bottle > Quit All Applications. Sikarugir: quit the app.
2. Open Terminal, type "cd " (with a space), drag this folder into the window and press Return.
3. ./m4dx check                  tells you if something is missing
4. ./m4dx list                   shows your bottles and Sikarugir apps
5. ./m4dx on "My Bottle"         turns M4DX on
6. Start your game as usual. The first start takes longer: the game's shaders are converted.

Only one game in a bottle:       ./m4dx on "My Bottle" --game Game.exe
Turn it off again:               ./m4dx off "My Bottle"

A Sikarugir app works the same way: ./m4dx on "My Game", or ./m4dx on and drag the app into the window.

Good to know
- Without --game, DirectX 11 games in that bottle don't start while M4DX is on.
- CrossOver and Sikarugir's own programs are not changed. "off" puts the files and settings back.
- After "on" you can delete this folder, but keep it (or download it again) to use "off" or "list".
  A copy of the command is also in ~/Library/Application Support/M4DX/current.
- New version: run its "./m4dx update". It updates every bottle that uses M4DX.
