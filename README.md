# Niri Taskbar (for Waybar)

> [!NOTE]
> This is a personal fork of [LawnGnome/niri-taskbar][upstream], with changes made to
> suit my own setup. Most people will want the [original project][upstream] instead.

This provides a [Waybar][waybar] taskbar for [Niri][niri].

The main shift from the builtin `wlr/taskbar` module is that each taskbar only
shows the windows on the workspace that's currently active on its output, so
switching workspaces gives you a fresh set of buttons. Windows are ordered by
their position in the workspace's columns, then window ID.

![Example screenshot](images/screenshot.png)

## Installation

If you package niri-taskbar for another distro/OS, please let me know and I'll
update the README.

### Arch Linux

@coreymwamba has kindly packaged this as [the `waybar-niri-taskbar` package in
the AUR][aur].

### From source

Users of other distributions and OSes will need to build from source.

### Requirements

- Rust 1.87.0 or later
- Niri (with a version corresponding to the version in the `niri-taskbar` crate
  version; eg `0.4.0+niri.26.04` is specifically for Niri 26.04)
- Gtk+ 3 (including the development package on distros that separate those out)
- Waybar 0.12.0 (or any version that's API compatible with 0.12, which will
  _probably_ include later versions, but I have no actual knowledge there)
- For [window previews](#window-previews), GStreamer's `gst-launch-1.0`, along
  with its OpenGL and PipeWire plugins. This is optional, and only needed when
  running the taskbar, not when building it.

### Building

The standard Rust build process should work fine:

```bash
$ cargo build --release
```

This will give you a shared library module at
`target/release/libniri_taskbar.so`. Feel free to move that wherever makes
sense.

## Configuration

This uses the normal configuration for a [CFFI Waybar module][cffi], which in
practice will look something like this:

```jsonc
{
  "modules_left": ["cffi/niri-taskbar"],
  // ...
  "cffi/niri-taskbar": {
    "module_path": "/your/path/to/libniri_taskbar.so",
  },
}
```

### Application highlighting

In addition to [notification support](#notifications), you can highlight
applications based on their app ID and title by configuring application rules in
the Waybar configuration.

For example, to highlight a Signal window that starts with `(1)` (or any other
number), indicating pending notifications, you could configure the taskbar like
so:

```jsonc
{
  "cffi/niri-taskbar": {
    // module_path
    "apps": {
      "signal": [
        {
          "match": "\\([0-9]+\\)$",
          "class": "unread",
        },
      ],
    },
  },
}
```

Each key within the `apps` object is a Wayland app ID, which can have one or
more rules set within it. Each rule must have a `match`, which is a regex that
will be matched against the window title, and a `class`, which is a CSS class
that will be added to the button element if the regex matches.

If more than one rule matches for a single app ID, all matching classes will be
added.

The easiest way to get the app ID for a window is to ask Niri with `niri msg
windows`. Note that app IDs are case sensitive.

### Columns

Windows that share a column in Niri share a slot on the taskbar, with their
buttons stacked in the same order as the windows: two windows split the slot in
half, three into thirds, and so on. Each part is a button for its own window.
Each slot is a box with the `column` class, and buttons that share a slot have
the `stacked` class, if you want to style them:

```css
.niri-taskbar .column {
  margin: 0 2px;
}
```

### Rearranging windows

Drag a button along the taskbar to move its window in Niri:

- Dragging a button sideways moves its window among the columns.
- Holding a button over the middle of another slot for a moment, until the slot
  is highlighted, stacks the window at the bottom of that column when you let go.
- Dragging a button out of the side of a stack takes its window out of the
  column, and puts it in a new column where you let go.
- Dragging a button up or down within a stack moves the window within its column.
- Dragging with the middle mouse button moves a whole stack at once.

The dragged window is focused, since that's the window Niri's move actions apply
to. Floating windows can't be moved this way (their buttons have the `floating`
class), and windows can only be stacked with others on the same workspace.

### Window actions and scrolling

- Right clicking a taskbar button opens a context menu (styled with the
  `niri-taskbar-menu` class) to float or tile the window, expel it from a
  column, pin or unpin it in the start menu, or close it.
- Middle clicking a button (without dragging) closes its window.
- Scrolling over the taskbar cycles focus between the windows on the bar.

Middle-click closing and scroll switching are on by default, and can be disabled:

```jsonc
{
  "cffi/niri-taskbar": {
    // other settings
    "middle_click_close": false,
    "scroll_to_switch": false,
  },
}
```

While a button is being dragged, a copy of it follows the pointer, and the
button itself is hidden, leaving a gap where the window will go. The copy has the
`dragging` class, plus `stacking` once letting go would stack it, and the slot it
would be stacked onto has the `stack-target` class, so they can be styled like the
others:

```css
.niri-taskbar button.dragging {
  opacity: 0.6;
}

.niri-taskbar .column.stack-target {
  background: rgba(255, 255, 255, 0.4);
}
```

### Window previews

Resting the pointer on a button shows the window's title and a live picture of the
window. The picture comes from Niri's screencast support, so while a preview is
shown:

- anything that shows when the screen is being recorded, such as Waybar's
  `privacy` module, will show a screencast.
- windows with a `block-out-from` window rule are blacked out.

If the window can't be captured, only the title is shown. You can also turn the
pictures off:

```jsonc
{
  "cffi/niri-taskbar": {
    // other settings
    "previews": {
      "enabled": false,
    },
  },
}
```

The preview has the `niri-taskbar-preview` class. It's in a window of its own, so
it isn't inside `.niri-taskbar`:

```css
.niri-taskbar-preview {
  background: #302330;
  border-radius: 3px;
}
```

### Start menu

You can add a start menu in the style of Windows 7, which is off by default:

```jsonc
{
  "cffi/niri-taskbar": {
    // other settings
    "start_menu": {
      "enabled": true,
    },
  },
}
```

This adds a start button before the taskbar. The menu lists your pinned
applications, followed by the ones you launch from it the most, with the rest under
"All Programs". Typing searches for applications and files: the arrow keys choose
one, Enter opens it, Ctrl+Enter opens the folder that a file is in, and Escape goes
back or closes the menu.

Right click on an application, including in search results, to run any desktop
actions it defines (such as opening a new private window) or to pin or unpin it.
Drag pinned applications up or down in the start menu to reorder them, or drag a
frequent application up into the pinned section to pin it. The first time that
you pin, unpin, or reorder something, the pins are saved to
`~/.local/state/niri-taskbar/pinned`, which is then used instead of the `pinned`
option. Delete the file to go back to the option. Right click on a file result to
open it, open its containing folder, or copy its path.

Files are searched for by name, in your home directory by default. There's no index to
set up: the menu looks for files whenever it's opened, and remembers their names. It
leaves out hidden files, and ones that are ignored by Git or an `.ignore` file.

Each file has its location below its name, which you can style with the `.location`
class. Images have thumbnails. So do other files, such as videos, if your file manager or
another application has already saved one.

These are all of the options:

```jsonc
"start_menu": {
  "enabled": true, // default: false
  // Whether to show the start button.
  "button": true,
  // An icon name, or the absolute path of an image.
  "icon": "start-here",
  "icon_size": 24,
  // Desktop entries to pin, until you change them from the menu. Default: your default
  // browser and file manager.
  "pinned": ["firefox", "org.gnome.Nautilus"],
  // Extra links for the right hand side. The icon is optional. Default: none.
  "links": [
    { "name": "Terminal", "command": "alacritty", "icon": "utilities-terminal" },
  ],
  // The shell commands for the shut down button, and the menu next to it. These are
  // the defaults.
  "power": {
    "shut_down": "systemctl poweroff",
    "log_off": "niri msg action quit --skip-confirmation",
    "lock": "loginctl lock-session",
    "restart": "systemctl reboot",
    "sleep": "systemctl suspend",
  },
  // Searching for files.
  "files": {
    "enabled": true,
    // Where to look.
    "directories": ["~"],
    // Names to leave out wherever they are, or paths if they have a slash, such as
    // ["node_modules", "~/Games"]. Default: none.
    "exclude": [],
    "max_results": 10,
    // Whether to show thumbnails of files.
    "thumbnails": true,
  },
  // Toggles the menu on the focused output when Waybar gets SIGRTMIN+9. Default:
  // none.
  "signal": 9,
}
```

Note that, as in Windows 7, the shut down button doesn't ask for confirmation.

With `signal` set, you can open the menu with a key binding in Niri:

```kdl
binds {
    Mod+S { spawn "pkill" "-RTMIN+9" "-x" "waybar"; }
}
```

The same command can open it from another module, such as your own start button. In
that case, set `button` to `false`, and the menu will open in the corner of the
screen.

The start button has the `niri-taskbar-start` class, plus `open` while the menu is
open. The menu has the `niri-taskbar-start-menu` class, with its left and right
sides in `.programs` and `.places`. The popover next to the shut down button is
separate, with the `niri-taskbar-power-options` class, as is the one for pinning
applications, with the `niri-taskbar-pin-options` class. Like previews, the menu is in
a window of its own:

```css
.niri-taskbar-start-menu {
  background: rgba(60, 20, 60, 0.9);
}
```

It also has its own layer surface, so you can have Niri blur what's behind it:

```kdl
layer-rule {
    match namespace="^niri-taskbar-start-menu$"
    background-effect {
        blur true
    }
}
```

### Multiple outputs

By default, the taskbar will only show applications running on the active
workspace of the same output as the taskbar itself. You can enable the
`show_all_outputs` option to show the applications on the active workspaces of
all outputs:

```jsonc
{
  "cffi/niri-taskbar": {
    // other settings
    "show_all_outputs": true,
  },
}
```

Note that multiple output support is currently experimental, and may have some
quirks. Please open an issue with your use case if it's not working as you
expect!

### Notifications

Notification support is enabled by default, and listens to notifications to
attempt to highlight the app that sent the notification. You can turn it off or
configure it with:

```jsonc
{
  "cffi/niri-taskbar": {
    // other settings
    "notifications": false,
  },
}
```

Highlighted buttons will gain the `.urgent` CSS class. Default styling is
included, but can be overridden [as described below](#styling).

## Styling

The taskbar uses [the same Gtk styling mechanism as Waybar][style]. The top
level taskbar element is given the class `.niri-taskbar`, and contains `button`
elements within it. Buttons receive `focused`, `urgent`, `stacked`, and
`floating` classes as appropriate.

The default styling assumes a dark background. It provides a basic hover
effect, and highlights the focused window.

For a light background, something like this is likely good:

```css
.niri-taskbar button:hover {
  background: rgba(0, 0, 0, 0.5);
}

.niri-taskbar button.focused {
  background: rgba(0, 0, 0, 0.3);
}
```

If you apply custom CSS classes using application rules as described above,
then those can be styled in the same way. For instance, with the `unread` class
demonstrated above, you could add a border highlight like so:

```css
.niri-taskbar button {
  /* This is useful to prevent the icon being resized when there's no unread. */
  border-bottom: solid 3px transparent;
}

.niri-taskbar button.unread {
  border-bottom: solid 3px white;
}
```

[aur]: https://aur.archlinux.org/packages/waybar-niri-taskbar
[cffi]: https://github.com/Alexays/Waybar/wiki/Module:-CFFI
[niri]: https://github.com/YaLTeR/niri
[style]: https://github.com/Alexays/Waybar/wiki/Styling
[upstream]: https://github.com/LawnGnome/niri-taskbar
[waybar]: https://github.com/Alexays/Waybar
