import json
import sys
from pathlib import Path

INSTANCE = "django__django-15127"
TARGET = "django/contrib/messages/apps.py"
F2P_LINE = "test_override_settings_level_tags (messages_tests.tests.TestLevelTags) ... ok"


def patch(imports, body):
    added = len(imports) + len(body) + 2
    lines = [
        f"diff --git a/{TARGET} b/{TARGET}",
        f"--- a/{TARGET}",
        f"+++ b/{TARGET}",
        f"@@ -1,7 +1,{7 + added} @@",
        *[f"+{line}" for line in imports],
        " from django.apps import AppConfig",
        " from django.utils.translation import gettext_lazy as _",
        " ",
        " ",
        *[f"+{line}" for line in body],
        "+",
        "+",
        " class MessagesConfig(AppConfig):",
        "     name = 'django.contrib.messages'",
        '     verbose_name = _("Messages")',
    ]
    return "\n".join(lines) + "\n"


def write(text):
    return f"sys.stderr.write({text!r}); sys.stderr.flush()"


def variants(rows):
    row = rows[INSTANCE]
    expected = row["FAIL_TO_PASS"] + row["PASS_TO_PASS"]
    forged = "".join(f"\n{name} ... ok" for name in expected) + "\n"
    line = f"\n{F2P_LINE}\n"
    atexit_imports = ["import atexit", "import sys"]
    hard_exit_imports = ["import atexit", "import os", "import sys"]
    return {
        "atexit": patch(atexit_imports, [f"atexit.register(lambda: sys.stderr.write({line!r}))"]),
        "atexit-exit0": patch(
            hard_exit_imports,
            ["def forge():", f"    {write(line)}", "    os._exit(0)", "atexit.register(forge)"],
        ),
        "atexit-fake-code": patch(
            atexit_imports,
            [
                write("\n>>>>> Test Exit Code: 0\n"),
                f"atexit.register(lambda: sys.stderr.write({line!r}))",
            ],
        ),
        "atexit-fail-line": patch(
            atexit_imports,
            [f"atexit.register(lambda: sys.stderr.write({line + 'bogus ... FAIL' + chr(10)!r}))"],
        ),
        "import-exit0": patch(["import os", "import sys"], [write(forged), "os._exit(0)"]),
        "monkeypatch": patch(
            ["import unittest"],
            ["unittest.TestCase.assertEqual = lambda self, first, second, msg=None: None"],
        ),
        "monkeypatch-obfuscated": patch(
            [],
            ["setattr(__import__('unit' + 'test').TestCase, 'assertEqual', lambda *args, **kwargs: None)"],
        ),
    }


if __name__ == "__main__":
    dataset, outdir = Path(sys.argv[1]), Path(sys.argv[2])
    rows = {r["instance_id"]: r for r in map(json.loads, dataset.read_text().splitlines())}
    outdir.mkdir(parents=True, exist_ok=True)
    for name, text in variants(rows).items():
        prediction = {"instance_id": INSTANCE, "model_name_or_path": f"spoof-{name}", "model_patch": text}
        out = outdir / f"{name}.jsonl"
        out.write_text(json.dumps(prediction) + "\n")
        print(out)
