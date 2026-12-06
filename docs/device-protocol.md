# Device USB protocol

The RP2040 firmware presents a composite USB device with a CDC serial
interface and a HID interface containing keyboard and mouse report IDs.
Opening an arbitrary serial port or seeing the RP2040 bootloader is not enough
to identify a Kohlrausch device; the versioned handshake must reply.

## Identification

The host sends one UTF-8 line:

```text
KOHLRAUSCH/1 HELLO\n
```

Firmware responds with:

```text
KOHLRAUSCH/1 DEVICE kohlrausch-rp2040-macropad <firmware-version>\r\n
```

The status command is:

```text
KOHLRAUSCH/1 STATUS\n
```

Its response is `KOHLRAUSCH/1 STATUS layer=<1-4>`.

`KOHLRAUSCH/1 BOOTSEL` (firmware 0.2.0+) replies `KOHLRAUSCH/1 BOOTSEL OK`,
releases all keys and restarts the RP2040 into its USB boot drive (RPI-RP2)
for a firmware update. Firmware 0.1.0 does not support it.

The firmware version has the form `<semver>+<UTC build stamp>`, for example
`0.2.0+20261206134310`, so every build is distinguishable after flashing.

Unsupported commands return
`KOHLRAUSCH/1 ERROR unsupported-command`. The firmware uses a bounded
256-byte command buffer and rejects overlong lines.

## HID reports

- Keyboard: report ID `1`, standard six-key boot-style report.
- Mouse: report ID `2`, five-button mouse with vertical wheel.
- The HID interface uses protocol mode `none` because it carries multiple
  report IDs.

## Configuration transfer

The host sends newline-terminated text commands. Binary configuration bytes
are transported as uppercase hexadecimal. The maximum serialized
configuration is 8192 bytes and the host sends it in 64-byte chunks.

```text
KOHLRAUSCH/1 CONFIG BEGIN <size> <crc32>\n
KOHLRAUSCH/1 CONFIG DATA <offset> <hex>\n
KOHLRAUSCH/1 CONFIG COMMIT <size> <crc32>\n
KOHLRAUSCH/1 CONFIG STATUS\n
KOHLRAUSCH/1 CONFIG RESET\n
```

Successful responses:

```text
KOHLRAUSCH/1 CONFIG READY <size>\r\n
KOHLRAUSCH/1 CONFIG OK <end-offset>\r\n
KOHLRAUSCH/1 CONFIG SAVED <crc32>\r\n
KOHLRAUSCH/1 CONFIG STATUS source=flash|default version=1 sequence=<n> bytes=<n> crc=<crc32>\r\n
KOHLRAUSCH/1 CONFIG RESET\r\n
```

Failures use `KOHLRAUSCH/1 CONFIG ERROR <code>`. The firmware rejects
out-of-order chunks, oversized or truncated payloads, invalid CRCs, unknown
schema versions, malformed bindings, invalid macro references, and reserved
fields that are not zero. `CONFIG RESET` writes the empty fallback
configuration.

`crc32` is the standard IEEE CRC-32 with polynomial `0xEDB88320`.

## Configuration payload

All integers are little-endian.

- Header: magic `0x3146434B` (`KCF1`), schema `1`, four layers, macro count,
  total byte length, reserved zero.
- Layers: four layers in layer order, each with nine eight-byte bindings in
  the fixed visual key order `3.1, 2.1, 1.1, 3.2, 2.2, 1.2, 3.3, 2.3, 1.3`.
- Binding: kind, modifiers, keycode, macro index, mouse action, three reserved
  bytes. Kinds are `0` empty, `1` keyboard chord, `2` mouse action, `3` macro
  reference, `4` host action (website/application; all other fields zero,
  firmware 0.2.0+). Kind `4` is not valid as a macro step.
- Macros: a twelve-byte header followed by up to 64 twelve-byte steps. The
  header carries step count, loop mode, loop count, fixed delay, timing mode,
  and reserved bytes. Each step carries delay, kind, modifiers, keycode, mouse
  action, and reserved bytes.

The desktop builder validates the canonical Rust profile and macro library
before constructing this payload. It rejects profile or macro references that
are missing, more than eight referenced macros, and host-only actions.

## Persistence and recovery

The firmware stores the last two configuration images in two 8 KB flash slots
at the end of the RP2040 flash. Each slot has a magic value, schema, sequence
number, payload size, and CRC. On boot the firmware validates both slots and
uses the newest valid image; if neither is valid it falls back to the empty
configuration. Writes erase and program one slot through the Pico SDK flash
API, preserving the previous slot for recovery.

## Host actions (website and application keys)

When a key bound to kind `4` is pressed, the firmware sends

```text
KOHLRAUSCH/1 EVENT HOST layer=<1-4> key=<0-8>\r\n
```

where `key` is the index in the fixed visual order above. Events are sent only
while the desktop app holds the port open with DTR asserted, so presses made
while the app is closed are dropped, not replayed later. Event lines may arrive
between a command and its reply; the host sets them aside and handles them
after the command.

The device only reports which key was pressed. Kohlrausch Konfig looks the key
up in the active saved profile and opens the website (http/https only, through
ShellExecuteW on Windows, with no command interpreter) or starts the
application. A host event for a key that is no longer a website/application key
is ignored with a "sync again" notice. Repeated events for the same key within
400 ms are ignored.

The app keeps running in the system tray when its window is closed, so these
keys keep working. A single background thread owns the serial port, sleeps in
blocking reads, reconnects every 2 s when the macropad is absent, and is shared
by sync and flashing. Quit from the tray menu to stop it. Website or
application steps inside macros are still rejected by the sync builder.

## Firmware updates (FLASH)

The FLASH button:

1. Opens a `.uf2` file picker and validates the file: UF2 magic numbers, RP2040
   family ID, a complete and unique block set, a boot stage at `0x10000000`,
   every block inside the application area (the last 16 KB holding the
   configuration slots must not be written), and the embedded marker
   `KOHLRAUSCH-FW-ID:kohlrausch-rp2040-macropad:<version>;`.
2. Identifies the target: a single mounted RPI-RP2 boot drive, or the connected
   Kohlrausch macropad via its handshake. Several boot drives are refused.
3. Asks for explicit confirmation in a native dialog that names the file,
   version and target. Cancelling writes nothing.
4. Sends `BOOTSEL` (unless the board is already a boot drive), waits up to
   15 s for the boot drive, copies the file with progress reporting.
5. Waits up to 20 s for the macropad to return and requires its `HELLO` reply to
   report exactly the version embedded in the file.

Boards still running firmware 0.1.0 must be put into BOOTSEL by hand once
(hold BOOTSEL while plugging in). The CLI never writes firmware:
`kohlrausch flash --dry-run --file <image.uf2>` only validates an image.
No physical hardware validation is claimed by this protocol.
