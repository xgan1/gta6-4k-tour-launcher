"""Forward one Nintendo Pro Controller's SDL state into one offline game session."""
import ctypes as c
import hashlib
import struct
import time

DLL_SHA256 = "66844f10251cc1c10619ed5d8e4e3224f564900ee6d69ba87d63de782addae40"
BUTTONS = (4, 8, 16, 32, 2, 0, 1, 4096, 8192, 1024, 2048, 64, 128, 256, 512)
PACKET = struct.Struct("<QI6hQ")


class TourCheats:
    """Send ordinary gamepad input to the open title's phone, once per chord."""
    UP, DOWN, LEFT, RIGHT = 64, 128, 256, 512
    SHOULDERS = 1024 | 2048
    DIRECTIONS = UP | DOWN | LEFT | RIGHT
    CODES = {UP: "LURDLUUU", LEFT: "LURDLRUL", RIGHT: "LURDLRUU", DOWN: "DURDLLUDDD"}

    def __init__(self):
        self.steps = []
        self.next_step = 0.0
        self.output = 0
        self.latched = False

    def sample(self, now, mask, capture, connected=True):
        if not connected:
            self.__init__()
            return mask
        direction = mask & self.DIRECTIONS
        if not capture:
            self.latched = False
        if mask & (4 | 8 | 16 | 32):
            self.steps.clear()
            self.output = 0
            self.latched = bool(capture)
            return mask
        if capture and not self.latched and not self.steps and direction in self.CODES:
            self.latched = True
            bits = dict(U=self.UP, D=self.DOWN, L=self.LEFT, R=self.RIGHT)
            # The phone samples the left bumper before the right. Allow its mode transition to finish.
            self.steps = [(self.UP, .14), (0, 6.8), (1024, 1.0), (self.SHOULDERS, 5.0)]
            for key in self.CODES[direction]:
                self.steps.extend([(self.SHOULDERS | bits[key], .45), (self.SHOULDERS, .55)])
            self.steps.append((0, .30))
            self.next_step = now
        if self.steps or self.output:
            if now >= self.next_step:
                self.output, duration = self.steps.pop(0) if self.steps else (0, 0)
                self.next_step = now + duration
            return self.output
        return mask & ~self.DIRECTIONS if capture else mask


def forward(dll, output, duration, parent_pid=0, tour_cheats=False):
    if hashlib.sha256(dll.read_bytes()).hexdigest() != DLL_SHA256:
        raise ValueError("SDL3 does not match the pinned upstream Windows library")
    sdl = c.CDLL(str(dll.resolve()), winmode=0x900)
    def api(name, result, *arguments):
        fn = getattr(sdl, "SDL_" + name)
        fn.argtypes, fn.restype = arguments, result
        return fn
    hint = api("SetHint", c.c_bool, c.c_char_p, c.c_char_p)
    init = api("Init", c.c_bool, c.c_uint32)
    update = api("UpdateGamepads", None)
    pump = api("PumpEvents", None)
    ids = api("GetGamepads", c.POINTER(c.c_uint32), c.POINTER(c.c_int))
    free = api("free", None, c.c_void_p)
    vendor = api("GetGamepadVendorForID", c.c_uint16, c.c_uint32)
    product = api("GetGamepadProductForID", c.c_uint16, c.c_uint32)
    open_pad = api("OpenGamepad", c.c_void_p, c.c_uint32)
    close = api("CloseGamepad", None, c.c_void_p)
    connected = api("GamepadConnected", c.c_bool, c.c_void_p)
    name = api("GetGamepadName", c.c_char_p, c.c_void_p)
    axis = api("GetGamepadAxis", c.c_int16, c.c_void_p, c.c_int)
    button = api("GetGamepadButton", c.c_bool, c.c_void_p, c.c_int)
    quit_sdl = api("Quit", None)
    tick = c.windll.kernel32.GetTickCount64
    tick.restype = c.c_uint64
    kernel = c.windll.kernel32
    kernel.OpenProcess.argtypes = [c.c_uint32, c.c_bool, c.c_uint32]
    kernel.OpenProcess.restype = c.c_void_p
    kernel.WaitForSingleObject.argtypes = [c.c_void_p, c.c_uint32]
    kernel.CloseHandle.argtypes = [c.c_void_p]
    parent = kernel.OpenProcess(0x100000, False, parent_pid) if parent_pid else None
    if parent_pid and not parent:
        return
    hint(b"SDL_JOYSTICK_HIDAPI_SWITCH", b"1")
    hint(b"SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS", b"1")
    if not init(0x2000):  # SDL_INIT_GAMEPAD includes joystick and events.
        raise RuntimeError(api("GetError", c.c_char_p)().decode(errors="replace"))
    pad = None
    seen = changes = active = 0
    last = None
    next_scan = 0
    started = time.monotonic()
    cheats = TourCheats() if tour_cheats else None
    try:
        # The parent creates a unique file. This process only publishes input.
        with output.open("r+b", buffering=0) as state:
            while not duration or time.monotonic() - started < duration:
                if parent and kernel.WaitForSingleObject(parent, 0) != 258:
                    break
                now = time.monotonic()
                pump()
                update()
                if pad and not connected(pad):
                    close(pad)
                    pad = None
                    last = None
                    print("Pro Controller disconnected", flush=True)
                if not pad and now >= next_scan:
                    count = c.c_int()
                    devices = ids(c.byref(count))
                    try:
                        for i in range(count.value):
                            device = devices[i]
                            if (vendor(device), product(device)) == (0x057e, 0x2009):
                                pad = open_pad(device)
                                if pad:
                                    print("Connected", name(pad).decode(errors="replace"), "057e:2009", flush=True)
                                    break
                    finally:
                        free(devices)
                    next_scan = now + 1
                axes = tuple(axis(pad,i) for i in range(6)) if pad else (0,)*6
                mask = sum(bit for i,bit in enumerate(BUTTONS) if pad and bit and button(pad,i))
                if pad:
                    seen += 1
                    active += bool(mask or any(abs(v)>5200 for v in axes))
                    changes += last is not None and last != mask
                    last = mask
                stamp = tick()
                if cheats:
                    mask = cheats.sample(now, mask, bool(pad and button(pad, 15)), bool(pad))
                state.seek(0)
                state.write(PACKET.pack(stamp, mask | (0x80000000 if pad else 0), *axes, stamp))
                time.sleep(.008 if pad else .15)
    finally:
        if pad:
            close(pad)
        quit_sdl()
        if parent:
            kernel.CloseHandle(parent)
    print(f"connected_samples={seen} active_samples={active} button_changes={changes}", flush=True)
