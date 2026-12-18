"""One trusted synthetic call; the statement after the call must not execute."""

import os
from pathlib import Path


def inert_call():
    Path("step-over-call-ran").write_text("synthetic call completed", encoding="utf-8")
    return 17


Path("step-over-owned-pid").write_text(str(os.getpid()), encoding="utf-8")
print("FORMA_STEP_OVER_SYNTHETIC_OUTPUT", flush=True)
number = inert_call()  # FORMA_STEP_OVER_FROM
Path("step-over-following-line-ran").write_text(str(number))  # FORMA_STEP_OVER_TO
