"""Synthetic local debuggee for the verified debugpy threads oracle."""

import os
import threading
from pathlib import Path

count = FORMA_WORKER_COUNT
ready = threading.Barrier(count + 1)
hold = threading.Event()


def fixture_worker():
    ready.wait(timeout=20)
    hold.wait(timeout=50)


workers = [
    threading.Thread(
        target=fixture_worker,
        name=f"THREAD_PRIVATE_LABEL_SENTINEL_{index}_\u202e",
        daemon=True,
    )
    for index in range(count)
]
for worker in workers:
    worker.start()
ready.wait(timeout=20)
Path("paused-fixture-pid").write_text(str(os.getpid()))
print("THREAD_PRIVATE_OUTPUT_SENTINEL", flush=True)

first = 1  # FORMA_FIRST_PAUSE
Path("between-thread-stops").write_text(str(first))
second = 2  # FORMA_SECOND_PAUSE
Path("after-thread-stops").write_text(str(second))
hold.set()
for worker in workers:
    worker.join(timeout=3)
