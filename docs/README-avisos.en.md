# AVISOS: lunarbar's notifier

[Español](README-avisos.md) · **English**

> **Status**: complete. The engine, the card stack that asks it, the history,
> `avisosctl` and the transport (real urgency, the category, the
> `desktop-entry`, the icon and the progress) are all in the tree.

AVISOS is the Eclipse desktop's notifier: what pops up when a program calls
`org.freedesktop.Notifications.Notify` (that is `notify-send`, libnotify,
`GNotification`, Firefox, Qt…) or when hunter raises an alert. Until recently
it was one fixed card: one size, one colour, one time on screen and three
buttons, with nothing the user could touch. Now it has
**[mako](https://github.com/emersion/mako)'s grammar**: a `key=value`
configuration file with **criteria sections** that say which notification
looks how, how long it lasts, what it groups with, what a click does, and
which ones are not shown at all.

The grammar is `mako(5)`'s option by option, so **a `~/.config/mako/config`
written for mako works here as it is**.

## Where the configuration lives

The first of these that exists is read:

1. `$XDG_CONFIG_HOME/lunar/avisos` (or `~/.config/lunar/avisos`)
2. `~/.config/lunar/avisos.conf`
3. `~/.config/mako/config`
4. `/etc/lunar/avisos`

`LUNAR_AVISOS_CONFIG=/path` reads that one alone. With no configuration at
all the desktop behaves exactly as before: the defaults **are** the card the
bar already drew.

A bad line does not leave the desktop without notifications: it is skipped,
kept with its file and line number, and the rest of the configuration is
applied.

## An example

```ini
# What is global holds for every notification.
max-visible=5
default-timeout=8000
sort=-time
on-button-right=dismiss
group-by=app-name

# And a criteria for its own.
[urgency=critical]
border-color=#ff5555
default-timeout=0

[app-name=firefox actionable]
on-button-left=invoke-action default

[summary~=^Backup]
history=0

# "Do not disturb": avisosctl mode -a no-molestar
[mode=no-molestar]
invisible=1
[mode=no-molestar urgency=critical]
invisible=0
```

Criteria are tried **in the order they are written** and **the last one
wins**, option by option: a criteria that only sets `border-color` leaves
everything else as it was.

## Options

### Of the whole configuration (outside a criteria only)

| Option | What it does | Default |
|---|---|---|
| `max-history=N` | Closed notifications remembered; `0` turns the history off | `100` |
| `sort=±time\|±priority` | By time or by urgency, `-` for most first | `-time` |
| `include=path` | Reads another configuration right there (absolute or `~/…`) | — |

### Of style

`font`, `background-color`, `text-color`, `border-color`,
`progress-color=[over\|source] #RRGGBBAA`, `width`, `height`, `outer-margin`,
`margin`, `padding`, `border-size`, `border-radius`, `icons`,
`max-icon-size`, `icon-path`, `icon-location`, `icon-border-radius`,
`markup`, `actions`, `history`, `format`, `text-alignment`,
`default-timeout`, `ignore-timeout`, `group-by`, `max-visible`, `output`,
`layer`, `anchor`, and `invisible` (inside a criteria only).

Colours are `#RRGGBB` or `#RRGGBBAA`. The four-edge measures (`margin`,
`padding`, `border-radius`, `outer-margin`) take **one** measure for all four
sides, **two** (vertical, horizontal), **three** (top, sides, bottom) or
**four** (top, right, bottom, left), separated by commas: `margin = 10,20,5`.

### Of the clicks

`on-button-left` (`invoke-default-action` by default), `on-button-middle`
(`none`), `on-button-right` (`dismiss`), `on-touch` (`dismiss`) and
`on-notify` (`none`, run as the notification arrives: that is where a sound
goes).

The actions are `none`, `dismiss [--no-history]`, `dismiss-all`,
`dismiss-group`, `invoke-action <action>`, `invoke-default-action` and
`exec <command>`.

## Criteria

```
[field=value field2="value with spaces" !actionable]
```

From the first pass (the notification itself): `app-name`, `app-icon`,
`summary`, `summary~` (a regular expression), `body`, `body~`, `urgency`
(`low`/`normal`/`critical`), `category`, `desktop-entry`, `actionable`,
`expiring` and `mode`.

From the second pass (where the notification ended up): `grouped`,
`group-index`, `hidden`, `output` and `anchor`. A second-pass criteria
**cannot move the notification**: if it tries to change `anchor`, `output` or
`group-by` that line is dropped with a problem of its own, because the
placement was already decided.

Yes-or-no fields can be written `[actionable]`, `[actionable=1]`,
`[actionable=true]` and the other way round `[!actionable]` or
`[actionable=0]`. A value with spaces goes in quotes or behind a backslash:
`[app-name="Google Chrome"]`, `[app-name=Google\ Chrome]`.

Three implicit criteria always head the list, as in mako: the empty one (the
defaults plus whatever is global), `[grouped]` (which gives the format
`(%g) %s` and hides the members of a group) and `[group-index=0]` (which
shows the first of each group again).

## Format

`format=` takes `%a` (program), `%s` (summary), `%b` (body), `%g` (how many
are in the group), `%i` (the id), and on the "rest" card `%h` (how many stay
hidden) and `%t` (how many there are in all). `%%` is a per cent sign and
`\n` a newline. The default is `%s\n%b`.

## How it departs from mako

- **Colours come from the palette, not from a constant.** A colour that is
  not set is the desktop look's (`eclipse`, `kde`, `win11`, `tecno`), so
  AVISOS follows the desktop instead of coming out blue. A colour that is set
  wins, as in mako.
- **`default-timeout` unset is not "for ever".** In mako the default is 0,
  which means no timeout; here, unset, the urgency decides (6 s for a low
  one, 12 s for a normal one, and a critical one waits until it is closed),
  which is what the bar did before. `default-timeout=0` still means "until it
  is closed".
- **There is no Pango.** `font` is a face of the bar's own text drawer, and
  `markup` **strips** the tags instead of drawing them: lunarbar links no
  Pango at all (see `tools/lunarbar/src/vtext.rs`).
- **`max-visible` is 3 by default**, which is what the card stack already
  showed, not mako's 5.
- **The regular expressions are `regex-lite`'s** and not POSIX ERE: the same
  everywhere a criteria uses one (classes, anchors, alternations,
  repetitions), with no backreferences and no look-around.

## What the transport carries

`eclipse-notifyd` (the owner of `org.freedesktop.Notifications`) writes a
`key=value` file into the `/run/hunter/notify` spool and the bar reads it.
The keys that carry what the criteria and the drawing need:

| key | where it comes from | what for |
|---|---|---|
| `urgency=low\|normal\|critical` | the `urgency` hint | the card's clock and the `urgency=` criteria |
| `category=` | the `category` hint | the `category=` criteria |
| `desktop-entry=` | the `desktop-entry` hint | the criteria, and finding the icon |
| `icon=` | the `app_icon` argument, or the `image-path` (and `image_path`) hint | the icon that is drawn |
| `value=` | the `value` hint, 0..=100 | the progress bar |

`severity=` is still written (it is hunter's scale and it is what paints the
card), so **an older bar that knows nothing of `urgency=` still colours it
right**. A producer that sends no urgency — hunter and everything that writes
through `hunterctl notify` — takes it from the severity, as before
(`info`→`low`, `warn`→`normal`, `crit`→`critical`).

### The icon

With `icons=1` (the default) the card looks for a PNG under three names,
nearest first: the one the program sent (`icon=`), its `.desktop` file's
(`desktop-entry=`) and the program's own name (`app=`) — the same ladder a
taskbar button climbs, and the reason a program that sends no icon gets one
anyway. Where there is an `icon-path`, its directories are looked in before
the theme, for `NAME.png` as given and in lower case. It is scaled to
`max-icon-size` (48 by default) and placed wherever `icon-location` says.

**Neither SVG nor `image-data`** (raw pixels inside the message) is decoded:
PNG only, which is what `tools/lunarbar/src/icons.rs` can read without
linking librsvg or gdk-pixbuf. That is why `GetCapabilities` advertises
`icon-static` and not `body-images`. `icon-border-radius` is read and not
used: rounding a PNG needs a mask and did not look worth what it costs.

### The progress

`value=` is drawn as a band from the left edge to its percentage. Without a
`progress-color` it is the severity's colour at 25 %, so the text can still
be read through it; with a colour set, `over` blends it with the background
(which is what mako does) and `source` paints it opaque.

## `avisosctl`

What `makoctl(1)` is to mako:

```
avisosctl dismiss [-a|--all] [-g|--group] [-h|--no-history] [-n <id>]
avisosctl restore
avisosctl invoke [-n <id>] [action]
avisosctl list [-j]
avisosctl history [-j]
avisosctl mode [-s <mode>...] [-a <mode>]... [-r <mode>]... [-t <mode>]...
avisosctl reload
```

Without `-n` the order goes to **the first** notification, which is the one
next to the bar. The numbers `-n` takes are the ones `avisosctl list` gives,
and **they are not reused**: an order naming an old one cannot land on the
card that took its place.

The good old "do not disturb" is two lines of configuration and one key:

```ini
[mode=no-molestar]
invisible=1
```
```
avisosctl mode -t no-molestar
```

It exits 0 when the order was left or the question answered, 1 when the order
makes no sense and **2 when lunarbar is not listening**, so a script can tell
the difference.

### How it talks to the bar

Through files under `$XDG_RUNTIME_DIR/lunar`, not through a bus: an order is
a file in `avisos.cmd/` that the bar reads on its next tick, and `list`,
`history` and `mode` are read straight out of the picture the bar leaves in
`avisos.state`. The reason is lunarbar's usual one: there is no event loop
beyond Wayland and a tick a second, and a session bus would be one more thing
that had to be up before a notification could be taken down.

## Where the code is

| Piece | File |
|---|---|
| Types, styles and defaults | `tools/lunarbar/src/avisos/mod.rs` |
| The configuration file | `tools/lunarbar/src/avisos/config.rs` |
| The criteria and the two passes | `tools/lunarbar/src/avisos/criteria.rs` |
| The format specifiers | `tools/lunarbar/src/avisos/format.rs` |
| Grouping, sorting and trimming | `tools/lunarbar/src/avisos/place.rs` |
| The card stack on screen | `tools/lunarbar/src/hunter_toast.rs` |
| What an alert is, and the spool | `tools/lunarbar/src/hunter_notify.rs` |
| The history (Super+N) | `tools/lunarbar/src/bin/lunarnotes.rs` |
| The orders and the state file | `tools/lunarbar/src/avisos/ctl.rs` |
| The control client | `tools/lunarbar/src/bin/avisosctl.rs` |
| The bus server | `tools/eclipse-dbusd/src/notify.rs` |
