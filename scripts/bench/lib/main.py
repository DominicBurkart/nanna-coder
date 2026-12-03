import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from benchlib import orchestrate, pipeline


def run():
    argv = sys.argv[1:]
    if argv[:1] == ["--inside"]:
        return getattr(pipeline, argv[1])(argv[2])
    return orchestrate.main(argv)


if __name__ == "__main__":
    sys.exit(run())
