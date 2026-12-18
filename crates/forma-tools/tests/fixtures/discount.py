"""Harmless local debugger fixture: session can inspect two integer locals."""
import os
from pathlib import Path


def net(subtotal, discount):
    adjusted = subtotal - discount
    Path("debuggee-finished").write_text(str(adjusted), encoding="utf-8")
    print("calculated", adjusted, "fixture marker in env:", "FORMA_FIXTURE_API_KEY" in os.environ)
    return adjusted


assert net(120, 20) == 100
