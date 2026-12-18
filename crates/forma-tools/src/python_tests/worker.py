# Fixed local stdlib worker. No paths or commands are interpolated into this
# source. Project code runs only after the caller explicitly opted into trust.
import json
import os
import stat
import sys
import unittest

FORMAT = "forma.unittest/1"
MAX_CASES = 1024
MAX_ID = 512
MAX_BYTES = 768 * 1024
MAX_TREE_ENTRIES = 4096
MAX_TREE_DEPTH = 16
MAX_SUITE_DEPTH = 32

# Save the one protocol writer before muting both user-facing descriptors.
# os.dup is non-inheritable. Python and native writes to fd 1/2 by tests and
# their ordinary subprocesses are discarded rather than logged or parsed.
protocol = os.fdopen(os.dup(1), "wb")
with open(os.devnull, "wb") as null:
    os.dup2(null.fileno(), 1)
    os.dup2(null.fileno(), 2)


class Refuse(Exception):
    def __init__(self, issue):
        self.issue = issue


def frame(issue=None, rows=None, suite_errors=0):
    value = {
        "format": FORMAT,
        "issue": issue,
        "suite_errors": suite_errors,
        "rows": [] if rows is None else rows,
    }
    encoded = json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    if len(encoded) > MAX_BYTES:
        return frame("limit")
    return encoded


def safe_id(name):
    if not isinstance(name, str) or len(name.encode("utf-8")) > MAX_ID:
        return False
    parts = name.split(".")
    return 3 <= len(parts) <= 32 and all(
        part.isidentifier() and all(ch == "_" or ch.isalnum() for ch in part)
        for part in parts
    )


def local_to(base, path):
    try:
        base = os.path.normcase(base)
        return os.path.commonpath([base, os.path.normcase(path)]) == base
    except (OSError, ValueError):
        return False


def indirect(metadata):
    return stat.S_ISLNK(metadata.st_mode) or bool(
        getattr(metadata, "st_file_attributes", 0) & 0x400
    )


def bounded_discovery_tree(start):
    # Normal unittest discovery recurses into packages. Refuse indirect
    # entries in those directories before imports; never follow a test or
    # package link. Unrelated ordinary directories without __init__.py are
    # not recursed into. A package-less tests folder can be --start itself.
    todo = [(start, 0)]
    visited = 0
    while todo:
        directory, depth = todo.pop()
        if depth > MAX_TREE_DEPTH:
            raise Refuse("limit")
        with os.scandir(directory) as entries:
            for entry in entries:
                visited += 1
                if visited > MAX_TREE_ENTRIES:
                    raise Refuse("limit")
                metadata = entry.stat(follow_symlinks=False)
                if indirect(metadata):
                    raise Refuse("unsupported_suite")
                if not stat.S_ISDIR(metadata.st_mode):
                    continue
                package = os.path.join(entry.path, "__init__.py")
                try:
                    initial = os.lstat(package)
                except FileNotFoundError:
                    continue
                if indirect(initial) or not stat.S_ISREG(initial.st_mode) or not entry.name.isidentifier():
                    raise Refuse("unsupported_suite")
                todo.append((entry.path, depth + 1))


def discover(project, start):
    try:
        bounded_discovery_tree(start)
        sys.path.insert(0, project)
        loader = unittest.TestLoader()
        suite = loader.discover(start, pattern="test*.py", top_level_dir=start)
    except Refuse:
        raise
    except BaseException:
        # Never retain exception values or traceback text in the protocol.
        raise Refuse("discovery") from None
    if loader.errors:
        raise Refuse("discovery")
    todo = [(suite, 0)]
    visited = 0
    seen = set()
    names = set()
    cases = []
    while todo:
        item, depth = todo.pop()
        visited += 1
        if visited > MAX_TREE_ENTRIES or depth > MAX_SUITE_DEPTH:
            raise Refuse("limit")
        if type(item) is unittest.TestSuite:
            if id(item) in seen:
                raise Refuse("unsupported_suite")
            seen.add(id(item))
            children = []
            for child in item:
                if len(children) + len(todo) >= MAX_TREE_ENTRIES:
                    raise Refuse("limit")
                children.append(child)
            todo.extend((child, depth + 1) for child in reversed(children))
            continue
        if isinstance(item, unittest.TestSuite) or not isinstance(item, unittest.TestCase):
            # Flattening a custom suite would silently discard its behavior.
            raise Refuse("unsupported_suite")
        cls = type(item)
        module = sys.modules.get(cls.__module__)
        source = getattr(module, "__file__", None)
        if not isinstance(source, str) or not local_to(start, os.path.realpath(source)):
            raise Refuse("unsupported_suite")
        method = getattr(item, "_testMethodName", None)
        if not isinstance(method, str):
            raise Refuse("unsupported_suite")
        # Use the structural live selector, not project-overridden id(),
        # __str__, repr, test docstrings or parameter payloads.
        name = ".".join((cls.__module__, cls.__qualname__, method))
        if not safe_id(name) or name in names:
            raise Refuse("unsupported_suite")
        if len(cases) >= MAX_CASES:
            raise Refuse("limit")
        names.add(name)
        cases.append((name, item))
    return cases


class Result(unittest.TestResult):
    def __init__(self, chosen):
        super().__init__()
        self.outcomes = {id(test): "not_run" for _, test in chosen}
        self.started = set()
        self.suite_errors = 0

    def suite_problem(self):
        self.suite_errors += 1
        if self.suite_errors > MAX_CASES:
            raise Refuse("limit")

    def mark(self, test, verdict):
        key = id(test)
        if key not in self.outcomes or key not in self.started:
            self.suite_problem()
            return
        scores = {"not_run": 0, "passed": 1, "skipped": 2, "expected_failure": 3,
                  "unexpected_success": 4, "failed": 5, "error": 6}
        if scores[verdict] > scores[self.outcomes[key]]:
            self.outcomes[key] = verdict

    def startTest(self, test):
        self.testsRun += 1
        key = id(test)
        if key in self.started or key not in self.outcomes:
            self.suite_problem()
        self.started.add(key)

    def stopTest(self, test):
        key = id(test)
        if self.outcomes.get(key) == "not_run":
            self.suite_problem()
            self.outcomes[key] = "error"

    def addSuccess(self, test):
        self.mark(test, "passed")

    def addFailure(self, test, _exception):
        self.mark(test, "failed")

    def addError(self, test, _exception):
        # A class/module fixture may call this with a non-case ErrorHolder.
        self.mark(test, "error")

    def addSkip(self, test, _reason):
        if id(test) not in self.outcomes and hasattr(test, "test_case"):
            test = test.test_case
        self.mark(test, "skipped")

    def addExpectedFailure(self, test, _exception):
        self.mark(test, "expected_failure")

    def addUnexpectedSuccess(self, test):
        self.mark(test, "unexpected_success")

    def addSubTest(self, test, _subtest, exception):
        # No subtest repr/arguments or failure traceback in results.
        if exception is not None:
            failure = issubclass(exception[0], test.failureException)
            self.mark(test, "failed" if failure else "error")


def main():
    if sys.implementation.name != "cpython" or sys.version_info < (3, 8):
        raise Refuse("interpreter")
    request = sys.stdin.buffer.read(MAX_BYTES + 1)
    if len(request) > MAX_BYTES:
        raise Refuse("limit")
    try:
        data = json.loads(request)
        if type(data) is not dict or set(data) != {"mode", "start", "selected"}:
            raise Refuse("input")
        mode, start, selected = data["mode"], data["start"], data["selected"]
        if (mode not in ("list", "run", "retry") or not isinstance(start, str)
                or not os.path.isabs(start) or type(selected) is not list
                or len(selected) > MAX_CASES or not all(safe_id(name) for name in selected)
                or len(set(selected)) != len(selected) or (mode == "list" and selected)
                or (mode == "retry" and not selected)):
            raise Refuse("input")
    except (TypeError, ValueError):
        raise Refuse("input") from None
    project = os.path.realpath(os.getcwd())
    start = os.path.realpath(start)
    if not local_to(project, start) or not os.path.isdir(start):
        raise Refuse("input")
    cases = discover(project, start)
    if mode == "list":
        return frame(rows=[{"id": name, "verdict": None} for name, _ in cases])
    if selected:
        wanted = set(selected)
        chosen = [(name, test) for name, test in cases if name in wanted]
        if len(chosen) != len(wanted):
            raise Refuse("stale_selection")
    else:
        chosen = cases
    outcome = Result(chosen)
    unittest.TestSuite([case for _, case in chosen]).run(outcome)
    rows = [{"id": name, "verdict": outcome.outcomes[id(test)]} for name, test in chosen]
    return frame(rows=rows, suite_errors=outcome.suite_errors)


try:
    message = main()
except Refuse as failure:
    message = frame(failure.issue)
except BaseException:
    message = frame("internal")
protocol.write(message)
protocol.flush()
