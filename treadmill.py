# /// script
# dependencies = ["bleak", "rich"]
# ///
"""Control a FitShow/FTMS treadmill (FS-846344) from the command line.

Usage:
Note: this machine's firmware takes Set Target Speed in 0.01 mph (matching
the console display), but reports Treadmill Data in 0.01 km/h per the FTMS
spec. `speed` therefore takes mph; `watch` shows both units.

  uv run treadmill.py info            # show device info + supported speed range
  uv run treadmill.py start           # start the belt
  uv run treadmill.py speed 2.8      # set target speed in mph (as on the display)
  uv run treadmill.py pause           # pause
  uv run treadmill.py stop            # stop
  uv run treadmill.py watch           # live dashboard with keyboard control:
                                      #   up/down (or +/-) speed ±0.1 mph, [/] ±0.5,
                                      #   s start, p pause, x stop, q quit
  uv run treadmill.py events          # log raw FTMS events (for protocol debugging)
  uv run treadmill.py                 # interactive mode: start/stop/pause/speed/watch/quit

Calorie-estimate options (defaults: 180 lb, 10% grade):
  uv run treadmill.py --weight 175 --incline 12 watch
"""
import argparse
import asyncio
import os
import struct
import sys
import termios
import time
import tty
from collections import deque

from bleak import BleakClient, BleakScanner
from rich.console import Console
from rich.live import Live
from rich.panel import Panel
from rich.table import Table
from rich.text import Text

NAME = "FS-846344"

# Defaults for the calorie estimate; override with --weight / --incline.
# The machine misreports its own incline over BLE, so the grade must be
# supplied by hand (10% ~= 6 degrees, measured).
DEFAULT_WEIGHT_LB = 180.0
DEFAULT_INCLINE_PCT = 10.0


def kcal_per_min(kmh: float, weight_kg: float, grade: float) -> float:
    """Gross energy expenditure via the ACSM walking/running equations."""
    m_min = kmh * 1000 / 60
    mph = kmh / 1.60934
    walk = 3.5 + 0.1 * m_min + 1.8 * m_min * grade
    run = 3.5 + 0.2 * m_min + 0.9 * m_min * grade
    if mph <= 3.7:  # walking equation valid up to ~3.7 mph
        vo2 = walk
    elif mph >= 5.0:  # running equation valid from ~5 mph
        vo2 = run
    else:  # blend across the walk/run transition
        f = (mph - 3.7) / (5.0 - 3.7)
        vo2 = walk * (1 - f) + run * f
    # VO2 is ml O2/kg/min; ~5 kcal burned per litre of O2.
    return vo2 * weight_kg / 1000 * 5

FEATURE = "00002acc-0000-1000-8000-00805f9b34fb"
TREADMILL_DATA = "00002acd-0000-1000-8000-00805f9b34fb"
TRAINING_STATUS = "00002ad3-0000-1000-8000-00805f9b34fb"
CONTROL_POINT = "00002ad9-0000-1000-8000-00805f9b34fb"
MACHINE_STATUS = "00002ada-0000-1000-8000-00805f9b34fb"
SPEED_RANGE = "00002ad4-0000-1000-8000-00805f9b34fb"
DEVICE_INFO_CHARS = {
    "Manufacturer": "00002a29-0000-1000-8000-00805f9b34fb",
    "Model": "00002a24-0000-1000-8000-00805f9b34fb",
    "Serial": "00002a25-0000-1000-8000-00805f9b34fb",
}

OP_REQUEST_CONTROL = 0x00
OP_RESET = 0x01
OP_SET_SPEED = 0x02
OP_START = 0x07
OP_STOP_PAUSE = 0x08

RESULT_CODES = {
    1: "SUCCESS",
    2: "OP CODE NOT SUPPORTED",
    3: "INVALID PARAMETER",
    4: "OPERATION FAILED",
    5: "CONTROL NOT PERMITTED",
}


def decode_machine_status(data: bytes) -> str | None:
    """Decode a Fitness Machine Status (0x2ADA) event to a short string."""
    if not data:
        return None
    op = data[0]
    if op == 0x02:
        return "paused" if len(data) > 1 and data[1] == 0x02 else "stopped"
    return {
        0x01: "reset",
        0x03: "stopped (safety key)",
        0x04: "running",
        0x05: f"target speed → {struct.unpack('<H', data[1:3])[0] / 100:.1f}"
        if len(data) >= 3
        else "target speed changed",
        0x06: "target incline changed",
        0xFF: "control permission lost",
    }.get(op)


class Treadmill:
    def __init__(self, client: BleakClient, weight_kg: float, grade: float):
        self.client = client
        self.weight_kg = weight_kg
        self.grade = grade
        self._response: asyncio.Future | None = None
        self._cmd_lock = asyncio.Lock()

    async def setup(self):
        await self.client.start_notify(CONTROL_POINT, self._on_indicate)
        await self.command(OP_REQUEST_CONTROL)

    def _on_indicate(self, _, data: bytearray):
        if self._response and not self._response.done():
            self._response.set_result(bytes(data))

    async def command(self, opcode: int, params: bytes = b"") -> str:
        async with self._cmd_lock:
            self._response = asyncio.get_event_loop().create_future()
            await self.client.write_gatt_char(
                CONTROL_POINT, bytes([opcode]) + params, response=True
            )
            try:
                data = await asyncio.wait_for(self._response, timeout=5)
            except asyncio.TimeoutError:
                return "NO RESPONSE"
            if len(data) >= 3 and data[0] == 0x80 and data[1] == opcode:
                return RESULT_CODES.get(data[2], f"code {data[2]}")
            return f"unexpected: {data.hex(' ')}"

    async def start(self):
        print("start:", await self.command(OP_START))

    async def stop(self):
        print("stop:", await self.command(OP_STOP_PAUSE, bytes([0x01])))

    async def pause(self):
        print("pause:", await self.command(OP_STOP_PAUSE, bytes([0x02])))

    async def set_speed(self, mph: float):
        # Firmware quirk: the target-speed field is consumed as 0.01 mph,
        # matching the console display, not 0.01 km/h as FTMS specifies.
        raw = round(mph * 100)
        result = await self.command(OP_SET_SPEED, struct.pack("<H", raw))
        print(f"speed {mph:.1f} mph ({mph * 1.60934:.1f} km/h):", result)

    async def info(self):
        for label, uuid in DEVICE_INFO_CHARS.items():
            try:
                value = (await self.client.read_gatt_char(uuid)).decode(errors="replace")
                print(f"{label}: {value}")
            except Exception:
                pass
        raw = await self.client.read_gatt_char(SPEED_RANGE)
        lo, hi, step = struct.unpack("<HHH", raw[:6])
        # Range is reported in the same mph-mislabeled units as Set Target Speed.
        print(f"Speed range: {lo / 100:.1f}–{hi / 100:.1f} mph, step {step / 100:.2f}")

    def _parse_data(self, data: bytearray) -> dict:
        """Decode a Treadmill Data (0x2ACD) notification into a dict."""
        flags = struct.unpack("<H", data[0:2])[0]
        offset = 2
        out = {}
        if not flags & 0x0001:  # instantaneous speed present (km/h per spec)
            out["kmh"] = struct.unpack("<H", data[offset : offset + 2])[0] / 100
            offset += 2
        if flags & 0x0002:  # average speed
            offset += 2
        if flags & 0x0004:  # total distance (uint24)
            out["dist_m"] = int.from_bytes(data[offset : offset + 3], "little")
            offset += 3
        if flags & 0x0008:  # inclination + ramp (this machine always reports 0)
            offset += 4
        if flags & 0x0010:  # elevation gain
            offset += 4
        if flags & 0x0020:  # instantaneous pace
            offset += 1
        if flags & 0x0040:  # average pace
            offset += 1
        if flags & 0x0080:  # expended energy: total kcal, per-hour, per-minute
            kcal = struct.unpack("<H", data[offset : offset + 2])[0]
            offset += 5
            if kcal != 0xFFFF:
                out["machine_kcal"] = kcal
        if flags & 0x0100:  # heart rate
            if data[offset]:
                out["hr"] = data[offset]
            offset += 1
        if flags & 0x0200:  # metabolic equivalent
            offset += 1
        if flags & 0x0400:  # elapsed time, seconds
            out["secs"] = struct.unpack("<H", data[offset : offset + 2])[0]
            offset += 2
        return out

    async def watch(self):
        console = Console()
        # Sparklines occupy the right half of the panel at a fixed width, so
        # the layout is full terminal width from the start and never resizes.
        spark_width = max(10, console.width // 2 - 4)
        speeds = deque(maxlen=spark_width)
        rates = deque(maxlen=spark_width)
        state = {}
        total_kcal = 0.0
        last_t = None
        target_mph = None
        status = ""
        belt = None  # "running" | "paused" | "stopped"; None if unknown
        # This firmware sends no status events and its Training Status always
        # reads "running", so belt state is inferred from the elapsed-time
        # counter: it ticks once per second while running and freezes when
        # paused or stopped (matching the console display).
        last_secs = None
        secs_wall = None  # wall clock when the counter last advanced
        CLOCK_FROZEN_AFTER = 2.5  # seconds without a tick → not running
        quit_event = asyncio.Event()

        def sparkline(values):
            blocks = "▁▂▃▄▅▆▇█"
            hi = max(values, default=0) or 1
            return "".join(blocks[min(7, int(v / hi * 8))] for v in values)

        def render():
            kmh = state.get("kmh", 0.0)
            if belt in ("paused", "stopped"):
                kmh = 0.0  # the machine reports a stale speed while paused
            rate = rates[-1] if rates else 0.0
            grid = Table.grid(padding=(0, 2), expand=True)
            grid.add_column(justify="right", style="bold cyan", width=6)
            grid.add_column(ratio=1, no_wrap=True, overflow="ellipsis")
            grid.add_column(
                style="green",
                no_wrap=True,
                overflow="crop",
                width=spark_width,
                justify="right",
            )
            rows = []
            if "secs" in state:
                secs = state["secs"]
                rows.append(("time", f"{secs // 60}:{secs % 60:02d}", ""))
            belt_txt = {
                "running": Text("▶ running", style="bold green"),
                "paused": Text("⏸ paused", style="bold yellow"),
                "stopped": Text("■ stopped", style="bold red"),
            }.get(belt, Text("unknown", style="dim"))
            rows.append(("state", belt_txt, ""))
            speed_txt = Text(f"{kmh / 1.60934:4.2f} mph ({kmh:4.2f} km/h)")
            if target_mph is not None:
                speed_txt.append(f" → {target_mph:.1f}", style="bold magenta")
            rows.append(("speed", speed_txt, sparkline(speeds)))
            rows.append(("burn", f"{rate:4.1f} kcal/min", sparkline(rates)))
            energy = Text(f"est {total_kcal:.1f} kcal", style="bold yellow")
            if "machine_kcal" in state:
                energy.append(f" · machine {state['machine_kcal']}", style="dim")
            rows.append(("energy", energy, ""))
            if "dist_m" in state:
                rows.append(("dist", f"{state['dist_m']} m", ""))
            if "hr" in state:
                rows.append(("hr", f"{state['hr']} bpm", ""))
            if status:
                rows.append(("", Text(status, style="dim italic"), ""))
            for i, row in enumerate(rows):
                if i:
                    grid.add_row("", "", "")  # blank line between metrics
                grid.add_row(*row)
            title = (
                f"{NAME} — {self.grade * 100:g}% grade, "
                f"{self.weight_kg / 0.45359237:g} lb"
            )
            keys = Text(
                "↑/↓ ±0.1 · [/] ±0.5 · s start · p pause · x stop · q quit"
            )
            return Panel(grid, title=title, subtitle=keys)

        with Live(render(), console=console, refresh_per_second=4) as live:

            def on_data(_, data: bytearray):
                nonlocal total_kcal, last_t, belt, last_secs, secs_wall
                state.update(self._parse_data(data))
                now = time.monotonic()
                secs = state.get("secs")
                if secs is not None:
                    if secs != last_secs:
                        if last_secs is not None:
                            belt = "running"  # counter advanced: belt moving
                        last_secs = secs
                        secs_wall = now
                    elif secs_wall is not None and now - secs_wall > CLOCK_FROZEN_AFTER:
                        # Counter frozen; the machine keeps reporting the old
                        # speed while paused, so use the speed to pick a label.
                        belt = "paused" if state.get("kmh", 0) > 0 else "stopped"
                kmh = state.get("kmh")
                if kmh is not None:
                    moving = kmh > 0 and belt == "running"
                    rate = (
                        kcal_per_min(kmh, self.weight_kg, self.grade)
                        if moving
                        else 0.0
                    )
                    if moving and last_t is not None:
                        # Cap the step so a notification gap can't dump a
                        # chunk of energy on resume.
                        total_kcal += rate * min(now - last_t, 2.0) / 60
                    last_t = now
                    speeds.append(kmh if belt not in ("paused", "stopped") else 0.0)
                    rates.append(rate)
                live.update(render())

            def set_belt(new: str):
                # Give the clock heuristic a grace period so it doesn't
                # immediately override an explicit state change.
                nonlocal belt, secs_wall
                belt = new
                secs_wall = time.monotonic()

            def on_machine_status(_, data: bytearray):
                nonlocal status
                msg = decode_machine_status(bytes(data))
                if not msg:
                    return
                if msg in ("paused", "running"):
                    set_belt(msg)
                elif msg in ("stopped", "stopped (safety key)", "reset"):
                    set_belt("stopped")
                status = f"machine: {msg}"
                live.update(render())

            pending_send = None

            async def send_target():
                nonlocal status
                await asyncio.sleep(0.3)  # debounce rapid key presses
                result = await self.command(
                    OP_SET_SPEED, struct.pack("<H", round(target_mph * 100))
                )
                status = f"set {target_mph:.1f} mph: {result}"
                live.update(render())

            def bump(delta):
                nonlocal target_mph, pending_send
                base = target_mph
                if base is None:  # first press: start from the current belt speed
                    base = round(state.get("kmh", 0.0) / 1.60934 * 10) / 10
                target_mph = min(6.0, max(0.6, round((base + delta) * 10) / 10))
                if pending_send and not pending_send.done():
                    pending_send.cancel()
                pending_send = asyncio.create_task(send_target())
                live.update(render())

            def run_cmd(label, opcode, params=b"", new_belt=None):
                async def go():
                    nonlocal status
                    result = await self.command(opcode, params)
                    status = f"{label}: {result}"
                    # This firmware sends no status events, so reflect our own
                    # successful commands in the state directly.
                    if new_belt and result == "SUCCESS":
                        set_belt(new_belt)
                    live.update(render())

                asyncio.create_task(go())

            def on_key():
                nonlocal target_mph, pending_send
                data = os.read(sys.stdin.fileno(), 16)
                if b"\x1b[A" in data:
                    bump(+0.1)
                elif b"\x1b[B" in data:
                    bump(-0.1)
                else:
                    for ch in data.decode(errors="ignore"):
                        if ch in "+=k":
                            bump(+0.1)
                        elif ch in "-_j":
                            bump(-0.1)
                        elif ch == "]":
                            bump(+0.5)
                        elif ch == "[":
                            bump(-0.5)
                        elif ch == "s":
                            run_cmd("start", OP_START, new_belt="running")
                        elif ch == "p":
                            run_cmd(
                                "pause", OP_STOP_PAUSE, bytes([0x02]),
                                new_belt="paused",
                            )
                        elif ch == "x":
                            target_mph = None
                            if pending_send and not pending_send.done():
                                pending_send.cancel()
                            run_cmd(
                                "stop", OP_STOP_PAUSE, bytes([0x01]),
                                new_belt="stopped",
                            )
                        elif ch == "q":
                            quit_event.set()

            loop = asyncio.get_event_loop()
            keys_enabled = sys.stdin.isatty()
            old_termios = None
            if keys_enabled:
                old_termios = termios.tcgetattr(sys.stdin.fileno())
                tty.setcbreak(sys.stdin.fileno())  # keys arrive without Enter
                loop.add_reader(sys.stdin.fileno(), on_key)

            await self.client.start_notify(TREADMILL_DATA, on_data)
            await self.client.start_notify(MACHINE_STATUS, on_machine_status)
            try:
                await quit_event.wait()
            except (KeyboardInterrupt, asyncio.CancelledError):
                pass
            finally:
                if pending_send and not pending_send.done():
                    pending_send.cancel()
                if keys_enabled:
                    loop.remove_reader(sys.stdin.fileno())
                    termios.tcsetattr(
                        sys.stdin.fileno(), termios.TCSADRAIN, old_termios
                    )
                await self.client.stop_notify(MACHINE_STATUS)
                await self.client.stop_notify(TREADMILL_DATA)


    async def events(self):
        """Log raw FTMS notifications with timestamps. Press buttons on the
        machine/remote while this runs to see what it actually sends."""
        t0 = time.monotonic()
        last = {}

        def stamp():
            return f"{time.monotonic() - t0:7.1f}s"

        def on_data(_, data: bytearray):
            nonlocal last
            parsed = self._parse_data(data)
            changed = {k: v for k, v in parsed.items() if last.get(k) != v}
            last = parsed
            if changed:  # clock ticks included: a frozen clock means paused
                print(f"{stamp()}  data      {changed}")

        def on_status(_, data: bytearray):
            msg = decode_machine_status(bytes(data)) or "unknown"
            print(f"{stamp()}  status    {bytes(data).hex(' ')}  ({msg})")

        def on_training(_, data: bytearray):
            print(f"{stamp()}  training  {bytes(data).hex(' ')}")

        await self.client.start_notify(TREADMILL_DATA, on_data)
        await self.client.start_notify(MACHINE_STATUS, on_status)
        await self.client.start_notify(TRAINING_STATUS, on_training)
        print("Logging FTMS events (Ctrl-C to stop). Try pause/resume on the remote now.")
        try:
            while True:
                await asyncio.sleep(1)
        except (KeyboardInterrupt, asyncio.CancelledError):
            pass
        finally:
            for uuid in (TREADMILL_DATA, MACHINE_STATUS, TRAINING_STATUS):
                await self.client.stop_notify(uuid)


async def interactive(tm: Treadmill):
    print("Commands: start | stop | pause | speed <mph> | info | watch | quit")
    loop = asyncio.get_event_loop()
    while True:
        try:
            line = (await loop.run_in_executor(None, input, "> ")).strip().lower()
        except (EOFError, KeyboardInterrupt):
            break
        if not line:
            continue
        cmd, *rest = line.split()
        try:
            if cmd == "start":
                await tm.start()
            elif cmd == "stop":
                await tm.stop()
            elif cmd == "pause":
                await tm.pause()
            elif cmd == "speed" and rest:
                await tm.set_speed(float(rest[0]))
            elif cmd == "info":
                await tm.info()
            elif cmd == "watch":
                await tm.watch()
            elif cmd in ("quit", "exit", "q"):
                break
            else:
                print("Unknown command.")
        except Exception as e:
            print(f"Error: {e}")


def parse_args():
    parser = argparse.ArgumentParser(
        description="Control a FitShow/FTMS treadmill.",
        epilog="With no command, starts interactive mode.",
    )
    parser.add_argument(
        "--weight",
        type=float,
        default=DEFAULT_WEIGHT_LB,
        metavar="LB",
        help=f"body weight in lb for calorie estimate (default {DEFAULT_WEIGHT_LB:g})",
    )
    parser.add_argument(
        "--incline",
        type=float,
        default=DEFAULT_INCLINE_PCT,
        metavar="PCT",
        help="treadmill grade in percent for calorie estimate "
        f"(default {DEFAULT_INCLINE_PCT:g}; the machine misreports its own)",
    )
    parser.add_argument(
        "command",
        nargs="?",
        choices=["info", "start", "stop", "pause", "speed", "watch", "events"],
        help="one-shot command (omit for interactive mode)",
    )
    parser.add_argument("value", nargs="?", type=float, help="speed in mph (for 'speed')")
    args = parser.parse_args()
    if args.command == "speed" and args.value is None:
        parser.error("'speed' requires a value in mph")
    return args


async def main():
    args = parse_args()
    print(f"Connecting to {NAME}...")
    device = await BleakScanner.find_device_by_name(NAME, timeout=20)
    if not device:
        print("Not found. Is the treadmill on and disconnected from the phone app?")
        sys.exit(1)
    async with BleakClient(device, timeout=30) as client:
        tm = Treadmill(client, args.weight * 0.45359237, args.incline / 100)
        await tm.setup()
        print("Connected, control granted.")
        if args.command is None:
            await interactive(tm)
        elif args.command == "info":
            await tm.info()
        elif args.command == "start":
            await tm.start()
        elif args.command == "stop":
            await tm.stop()
        elif args.command == "pause":
            await tm.pause()
        elif args.command == "speed":
            await tm.set_speed(args.value)
        elif args.command == "watch":
            await tm.watch()
        elif args.command == "events":
            await tm.events()


if __name__ == "__main__":
    asyncio.run(main())
