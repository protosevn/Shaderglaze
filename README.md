# Shaderglaze

Real-time shader effects for Linux desktops. Shaderglaze takes a screen, a
window, a camera or an image, and shows it through a GPU shader: CRT
televisions, handheld displays, video tape, upscalers, or anything else written
in the slang shader format that RetroArch uses.

It began as a rewrite in Rust of
[ShaderGlass](https://github.com/mausimus/ShaderGlass) by mausimus, which is for
Windows. Capture goes through PipeWire and the desktop portal, rendering through
Vulkan, and the interface is GTK 4 with libadwaita.

![Shaderglaze showing its test pattern through the Glaze CRT shader](data/screenshot.png)

## Installing

Download the AppImage from the
[latest release](https://github.com/protosevn/Shaderglaze/releases/latest), make
it executable, and open it:

```sh
chmod +x Shaderglaze-*.AppImage
./Shaderglaze-*.AppImage
```

It is for 64-bit PCs with a graphics driver that supports Vulkan 1.3, and needs a
system from 2024 or newer, such as Ubuntu 24.04, Debian 13, Fedora 40 or Arch
Linux. If it complains about FUSE, start it with `--appimage-extract-and-run`.

GTK is included, but gamescope is not: install your distribution's package to
launch games. The AppImage adds two small files to
`~/.local/share/applications`: a hidden entry when it first launches a game, so
that GNOME does not ask to share it every time, and a launcher when global
shortcuts are turned on, because desktops only grant those to applications that
they know.

Capturing needs a desktop portal that supports screen casting, such as those of
GNOME, KDE Plasma, Hyprland or wlroots compositors. Only GNOME has been tested.

## Building

You need Rust 1.92 or newer, a C toolchain with clang, and the development files
of GTK 4.16, libadwaita 1.6, PipeWire 1.0 and shaderc. The GPU driver must
support Vulkan 1.3. On Arch Linux:

```sh
sudo pacman -S --needed rust clang pkgconf gtk4 libadwaita pipewire shaderc vulkan-icd-loader
```

Then get the code, build it, and install it for your user or for everyone:

```sh
git clone https://github.com/protosevn/Shaderglaze
cd Shaderglaze
make
make install PREFIX=~/.local
```

```sh
sudo make install
```

`cargo run --release` works too. Installing adds the launcher and icon, which the
desktop also uses to name the application in its permission dialogs. It also adds
a hidden entry for gamescope, without which GNOME asks to share a launched game
every time.

`make appimage` builds the AppImage in a Debian container with podman or docker,
and puts it into `target/appimage`.

## Using it

Pick a source from the welcome page or the **Source** menu, then a shader from
the sidebar. **Parameters** has the shader's own settings, and **Display** has
pixel size, pixel shape, zoom, frame rate, in-between frames, HDR, orientation and
cropping.

*Pixel size* matters most. Shaders for old hardware expect the small picture that
hardware made, and not the enlarged one on your screen. With **Automatic**,
Shaderglaze measures in the picture how large the game's pixels are, in both
directions, and follows when the game changes its resolution.

It can only do that if the pixels have sharp edges. So turn off smoothing (also
called bilinear filtering) in the game or emulator, and capture its window rather
than a screen full of other things. For everything else, choose a size yourself:
3× if the game is shown at three times its original size.

Many games were not made of square pixels, and are stretched to 4:3. If you chose
a size and see faint lines across the picture at regular intervals, it fits the
width but not the height. Set **Original height** to the number of lines that the
game has, often 240, 224, 216 or 200.

Five shaders are built in. **Download** in the sidebar fetches the
[libretro collection](https://github.com/libretro/slang-shaders), which has over
2,000 more. Presets that RetroArch has installed are found by themselves, and
other folders can be added in the preferences.

| Key | Action | Key | Action |
| --- | --- | --- | --- |
| `A` | Shader on or off | `G`, `F11` | Fullscreen |
| `N` | Next shader | `M`, `F9` | Sidebar |
| `R` | Random shader | `S`, `Print` | Save a snapshot |
| `P`, `O` | Larger or smaller pixels | `C` | Show or hide the mouse pointer |
| `T` | Pause | `X` | Click-through on or off |
| `Ctrl+?` | All shortcuts | | |

Shortcuts that work while another application has the focus can be turned on in
the preferences, if the desktop supports them. They are `Ctrl+Super` with `P`
(pause), `S` (snapshot), `A` (shader), `N` (next shader), `G` (fullscreen) and
`X` (click-through), unless you change them in the desktop's dialog.

Profiles (`.sgp`) keep the shader, its parameters and the display settings. They
follow the format of ShaderGlass, so its profiles can be opened here. Settings
that do not exist here are ignored, and so is the capture source.

### Playing through the shader

Many games and emulators only listen while they are the active window. With
click-through, the picture lies in front of the game like a sheet of glass, and
the mouse and keyboard go to the game. There are two ways to get there.

**Launch the game from Shaderglaze.** Choose **Launch a Game…** in the **Source**
menu, then an installed game or any program file. It runs inside
[gamescope](https://github.com/ValveSoftware/gamescope), which has to be
installed, and click-through is on from the start. The first time, the desktop
asks what to share: pick the game, and leave *Remember this selection* on. A game
that is launched keeps running if you close Shaderglaze. Steam games are not
listed, because Steam would start them outside gamescope.

To do the same from a menu entry or another launcher, put `shaderglaze --launch`
in front of the game's own command. Shaderglaze then closes when the game does.

**Or use a game that is already running:**

1. Make the game fullscreen or borderless, and capture its window.
2. Press `X`, or choose **Click Through** in the **Source** menu. The picture
   fills the screen, and the window of Shaderglaze steps aside.

To stop, return to Shaderglaze with `Alt+Tab`, or press `Ctrl+Super+X` if global
shortcuts are on. It also stops when the game closes, and comes back with the next
game you capture.

If the gamepad works but the mouse does not, click-through is off. Many games read
gamepads even while another window is active, so only the mouse and keyboard show
that Shaderglaze is in the way. A click on the picture in fullscreen then offers to
turn click-through on.

- Clicks land where the game's window really is. If the game is smaller than the
  screen, or the picture is cropped, zoomed or stretched, that is not where you
  see it.
- Shaders that curve the picture move it a little, most of all near the corners.
  Turn the curvature down in **Parameters** if you need to aim there.
- You may see two mouse pointers, the real one and the one in the picture. `C`
  hides the one in the picture.
- Staying in front takes an X11 server, because Wayland does not let applications
  do that. Nearly every desktop has one, as Xwayland. Without it, Shaderglaze
  goes fullscreen instead, and you have to press `Alt+Space` and choose **Always
  on Top** yourself.

### Fast screens

A CRT draws each picture from top to bottom with a beam, and any spot is dark most
of the time. That is why motion looks so clear on one. The shaders in
`subframe-bfi` imitate this, such as the
[beam simulator by Blur Busters](https://blurbusters.com/crt-simulation-in-a-gpu-shader-looks-better-than-bfi/),
and need several pictures for each one of the game: at least two, so a screen with
120 Hz, and better four or more.

With **In-between frames** on **Automatic**, they get as many as fit between the 60
pictures per second of a game, which are six at 360 Hz. If your graphics card cannot
keep up, there are fewer.

These shaders flicker by design. Do not use them if you are sensitive to that.

### HDR

Some shaders use the brightness of HDR screens to make up for the light that masks,
scanlines and beams take away, even though the game itself is not HDR. Sony Megatron
is one, in the folder `hdr`. This works if

- the screen is in HDR mode, in the settings of the desktop,
- the game was launched from Shaderglaze, in the menu or with `--launch`,
- click-through is on, which it is after launching a game.

Then **Automatic** uses HDR for shaders that were made for it. **On** uses it for all
of them, and **HDR brightness** sets how bright white is. Shaders often have settings
of their own for this in **Parameters**: enter what your screen can do as peak
luminance.

Everywhere else, such as in the window and in snapshots, those shaders make an
ordinary picture.

### Command line

```sh
shaderglaze --capture --fullscreen            # choose what to capture, then fill the screen
shaderglaze picture.png crt.slangp            # open an image with a shader
shaderglaze --launch ./game --its-options     # start a game and play it through the shader
shaderglaze render -i in.png -s "Glaze CRT" --size 1920x1440 -o out.png
shaderglaze list crt                          # find shaders
shaderglaze parameters "Glaze CRT"            # what can be set with --set
shaderglaze check my-shaders/                 # compile everything in a folder
```

`shaderglaze --help` lists the rest.

## Differences from ShaderGlass

- **No glass mode.** ShaderGlass can float over the desktop and filter what is
  behind it. Wayland does not tell a window where it is or show it what lies
  below, so Shaderglaze always shows a chosen source in its own window.
- **Capturing the screen that Shaderglaze is on** gives a hall of mirrors.
  Capture a window instead, or put Shaderglaze on another screen.
- **Always on top only with click-through.** For the window itself, most desktops
  offer it in the window menu.
- **HDR only for games launched from Shaderglaze.** See [HDR](#hdr). The brightness
  of HDR games is not captured.
- **Click-through always fills a screen.** See
  [Playing through the shader](#playing-through-the-shader).

## How it is put together

| Crate | Purpose |
| --- | --- |
| `glaze-shader` | Reads presets, compiles slang to SPIR-V and reflects it |
| `glaze-render` | Runs the passes with Vulkan and shares images as dmabufs |
| `glaze-capture` | Portal, PipeWire streams, cameras and images |
| `shaderglaze` | The application and command line |

Captured frames and finished pictures are passed around as dmabufs, so they stay
on the GPU. Where that is not possible they are copied through memory.

```sh
cargo test --workspace                        # some tests need a Vulkan GPU
cargo run --release -p glaze-render --example library -- path/to/slang-shaders
```

The second command renders every preset in a folder, with the Vulkan validation
layer, and lists those that fail. All 2,692 in the libretro collection load, and
the validation layer has no complaints. Two of them stay black:

- `ntsc/ntsc-xot` reads outside its own arrays, which gives a different result on
  every GPU.
- `crt-super-xbr` in the folder `bezel/Mega_Bezel/shaders` is a part of Mega
  Bezel, and needs the rest of it.

Shaderglaze makes up for some mistakes in presets: a texture that nothing provides
is empty, and values that a vertex shader forgets to write are zero.
`shaderglaze check` reports missing textures.

Set `SHADERGLAZE_VALIDATION=1` to use the Vulkan validation layer, and `RUST_LOG`
to see more messages.

## Licence

GNU General Public License v3.0, like ShaderGlass. See [LICENSE](LICENSE).

Shaderglaze is based on
[ShaderGlass](https://github.com/mausimus/ShaderGlass), Copyright (C) 2021-2025
mausimus (mausimus.net). It was rewritten in Rust for Linux in December 2026, and
is a separate project: please do not report its problems to ShaderGlass.

The shaders of the libretro collection are not part of this repository and have
their own licences.
