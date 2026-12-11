#!/usr/bin/env python3
"""Retry the same native signature when Apple's timestamp service is unavailable."""
import os
import selectors
import signal
import subprocess
import sys
import time

CODESIGN = "/usr/bin/codesign"
MAX_RETRIES = 10
TOTAL_SECONDS = 5 * 60
RETRY_SECONDS = 15
DIAGNOSTIC_BYTES = 65536
POLL_SECONDS = 0.1
OUTPUT_SECONDS = 0.1
TIMESTAMP_ERRORS = (
    b"A timestamp was expected but was not found.",
    b"The timestamp service is not available.",
)


def timestamp_error(stderr):
    """Recognize only signing output with a known timestamp failure."""
    diagnosed = False
    for line in stderr.splitlines():
        if any(line == message or line.endswith(b": " + message) for message in TIMESTAMP_ERRORS):
            diagnosed = True
        elif line and not line.endswith(b": replacing existing signature"):
            return False
    return diagnosed


# Only this child can block on the caller's actual output descriptors.
OUTPUT_EMITTER = """
import os
import sys

packet = sys.stdin.buffer.read()
split = 4 + int.from_bytes(packet[:4], 'big')
for fd, data in ((2, packet[4:split]), (1, packet[split:])):
    while data:
        try:
            count = os.write(fd, data)
        except OSError:
            break
        if not count:
            break
        data = data[count:]
"""

def forward(deadline, *, stdout=b"", stderr=b""):
    if not stdout and not stderr:
        return
    until = min(deadline, time.monotonic() + OUTPUT_SECONDS)
    if until <= time.monotonic():
        return
    packet = len(stderr).to_bytes(4, "big") + stderr + stdout
    try:
        emitter = subprocess.Popen([sys.executable, "-I", "-c", OUTPUT_EMITTER],
                                   stdin=subprocess.PIPE)
    except OSError:
        return  # Diagnostics must not become a signing failure.
    try:
        remaining = until - time.monotonic()
        if remaining > 0:
            emitter.communicate(packet, timeout=remaining)
    except (OSError, subprocess.TimeoutExpired):
        pass
    finally:
        if emitter.poll() is None:
            emitter.kill()
            try:
                emitter.wait(timeout=5)
            except subprocess.TimeoutExpired:
                # An unknown child must stop the wrapper before another sign.
                raise SystemExit(1) from None
        emitter.stdin.close()


def attempt(command, deadline, check_cancelled, captured):
    def wait_interval():
        check_cancelled()
        # Reserve time to retire the signer and forward its diagnostics.
        remaining = deadline - OUTPUT_SECONDS - time.monotonic()
        if remaining <= 0:
            raise subprocess.TimeoutExpired(command, TOTAL_SECONDS)
        return min(remaining, POLL_SECONDS)

    wait_interval()
    # Keep the signer in the package's process group so the outer release
    # owner can still retire it. Drain both bounded streams before forwarding.
    process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE)
    stderr_complete = True
    try:
        with selectors.DefaultSelector() as ready:
            ready.register(process.stdout, selectors.EVENT_READ, 1)
            ready.register(process.stderr, selectors.EVENT_READ, 2)
            while ready.get_map():
                for key, _ in ready.select(wait_interval()):
                    chunk = os.read(key.fd, 8192)
                    if not chunk:
                        ready.unregister(key.fileobj)
                        continue
                    output = captured[key.data]
                    available = DIAGNOSTIC_BYTES - len(output)
                    output.extend(chunk[:available])
                    if key.data == 2 and len(chunk) > available:
                        stderr_complete = False
        while True:
            interval = wait_interval()
            try:
                status = process.wait(timeout=interval)
                break
            except subprocess.TimeoutExpired:
                continue
    finally:
        if process.poll() is None:
            process.kill()
            process.wait(timeout=5)
        process.stdout.close()
        process.stderr.close()
    return status, stderr_complete and timestamp_error(captured[2])


def sign(identity, *arguments):
    deadline = time.monotonic() + TOTAL_SECONDS
    cancelled = None

    def on_signal(number, _frame):
        # Defer cancellation until the caller can retire the tracked process.
        nonlocal cancelled
        cancelled = number

    def check_cancelled():
        if cancelled is not None:
            raise SystemExit(128 + cancelled)

    handlers = {number: signal.signal(number, on_signal)
                for number in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP)}
    try:
        if not identity or identity == "-":
            raise ValueError("Timestamped signing requires a named signing identity")
        command = [CODESIGN, "--force", "--sign", identity, "--timestamp", *arguments]
        for retry in range(MAX_RETRIES + 1):
            captured = {1: bytearray(), 2: bytearray()}
            try:
                status, transient = attempt(command, deadline, check_cancelled, captured)
            except subprocess.TimeoutExpired:
                check_cancelled()
                # Deliver the reason on stderr before a blocked stdout can spend the output budget.
                captured[2].extend(b"Code signing exceeded its five-minute timestamp deadline.\n")
                raise SystemExit(1) from None
            finally:
                forward(deadline, stdout=captured[1], stderr=captured[2])
                check_cancelled()
            if status == 0:
                return
            next_attempt = time.monotonic() + RETRY_SECONDS
            if (status < 0 or not transient or retry == MAX_RETRIES
                    or next_attempt >= deadline - OUTPUT_SECONDS):
                raise SystemExit(status if status > 0 else 128 - status)
            message = f"Code signing timestamp unavailable. Retrying ({retry + 1}/{MAX_RETRIES}).\n"
            forward(deadline, stderr=message.encode())
            while (remaining := next_attempt - time.monotonic()) > 0:
                check_cancelled()
                time.sleep(min(remaining, POLL_SECONDS))
    except (OSError, ValueError) as error:
        check_cancelled()
        forward(deadline, stderr=f"Code signing failed: {error}\n".encode())
        raise SystemExit(1) from None
    finally:
        for number, previous in handlers.items():
            signal.signal(number, previous)


if __name__ == "__main__":
    sign(*sys.argv[1:])
