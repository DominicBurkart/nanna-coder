import hashlib
import importlib.util
import json
import os
import random
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

SCRIPT = Path(__file__).resolve().with_name("build_corpus.py")
SPEC = importlib.util.spec_from_file_location("build_corpus", SCRIPT)
bc = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bc)


def clean_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(
        GIT_CONFIG_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_AUTHOR_NAME="t",
        GIT_AUTHOR_EMAIL="t@example.invalid",
        GIT_COMMITTER_NAME="t",
        GIT_COMMITTER_EMAIL="t@example.invalid",
        LC_ALL="C",
    )
    return env


def git(repo, *args, check=True):
    done = subprocess.run(
        ["git", "-c", "commit.gpgsign=false", "-C", str(repo), *args],
        env=clean_env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if check and done.returncode != 0:
        raise AssertionError(done.stderr.decode())
    return done.stdout.decode().strip()


def write(repo, files):
    for name, text in files.items():
        path = Path(repo) / name
        if text is None:
            path.unlink()
            continue
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(text if isinstance(text, bytes) else text.encode())


def commit(repo, files, message):
    write(repo, files)
    git(repo, "add", "-A")
    git(repo, "commit", "-q", "--allow-empty", "-m", message)
    return git(repo, "rev-parse", "HEAD")


def make_repo(root, name, remote=None):
    repo = Path(root) / name
    repo.mkdir(parents=True)
    git(repo, "init", "-q", "-b", "main")
    commit(repo, {"LICENSE": "licence text\n"}, "init")
    if remote:
        git(repo, "remote", "add", "origin", remote)
    return repo


def make_merge(repo, base, ours, theirs, resolved, tag, publish=True):
    git(repo, "checkout", "-q", "main")
    commit(repo, base, "base " + tag)
    git(repo, "checkout", "-q", "-b", "side-" + tag)
    commit(repo, theirs, "theirs " + tag)
    git(repo, "checkout", "-q", "main")
    commit(repo, ours, "ours " + tag)
    git(repo, "merge", "--no-ff", "--no-commit", "side-" + tag, check=False)
    sha = commit(repo, resolved, "merge " + tag)
    if publish:
        git(repo, "update-ref", "refs/remotes/origin/main", sha)
    return sha


def simple_merge(repo, name, tag, resolved=None, publish=True, line=None):
    line = line or "value_" + tag
    base = {name: "head\ntail\n"}
    ours = {name: "head\nours " + line + "\ntail\n"}
    theirs = {name: "head\ntheirs " + line + "\ntail\n"}
    if resolved is None:
        resolved = "head\nours " + line + "\ntheirs " + line + "\ntail\n"
    return make_merge(repo, base, ours, theirs, {name: resolved}, tag, publish)


class FakeGh:
    def __init__(self, repos=None, commits=True):
        self.repos = repos or {}
        self.commits = commits
        self.calls = []

    def __call__(self, args):
        self.calls.append(list(args))
        path = args[1]
        parts = path.split("/")
        slug = "/".join(parts[1:3]).lower()
        info = self.repos.get(slug)
        if info is None:
            return False, "Not Found"
        if len(parts) > 3:
            return (True, parts[4]) if self.commits else (False, "Not Found")
        if args[-1] == ".private":
            return True, info.get("private", "false")
        if args[-1] == ".fork":
            return True, info.get("fork", "false")
        return True, info.get("license", "MIT")


def snapshot(repo):
    digest = {}
    for path in sorted(Path(repo).rglob("*")):
        if path.is_file():
            digest[str(path.relative_to(repo))] = hashlib.sha256(
                path.read_bytes()
            ).hexdigest()
    return digest


def conflicted(ours, theirs, base=""):
    return (
        "a\n<<<<<<< ours\n"
        + ours
        + "||||||| base\n"
        + base
        + "=======\n"
        + theirs
        + ">>>>>>> theirs\nz\n"
    )


class Temp(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.tmp = Path(self._tmp.name)
        self.local = self.tmp / "local"
        self.root = self.tmp / "artifacts"
        self.root.mkdir()


class ClassifyTests(unittest.TestCase):
    def classify(self, gold, ours="o\n", theirs="t\n", base="b\n"):
        segments = bc.parse_conflicted(
            conflicted(ours, theirs, base), "ours", "theirs"
        )
        return bc.classify(segments, gold)

    def test_four_strategies_are_trivial(self):
        for gold in ["a\no\nz\n", "a\nt\nz\n", "a\no\nt\nz\n", "a\nt\no\nz\n"]:
            self.assertEqual(self.classify(gold), "trivial", gold)

    def test_whitespace_only_differences_are_trivial(self):
        self.assertEqual(self.classify("a\n\no  \nt\r\n\nz\n"), "trivial")

    def test_indentation_change_is_semantic(self):
        self.assertEqual(self.classify("a\n    o\nz\n"), "semantic")

    def test_other_resolutions_are_semantic(self):
        for gold in ["a\nn\nz\n", "a\nb\nz\n", "a\nz\n", "a2\no\nz\n", "a\no\nz\ny\n"]:
            self.assertEqual(self.classify(gold), "semantic", gold)

    def test_taking_an_empty_side_is_trivial(self):
        self.assertEqual(self.classify("a\nz\n", ours=""), "trivial")

    def test_random_per_hunk_strategies_are_trivial(self):
        rng = random.Random(7)
        for _ in range(200):
            text, gold = [], []
            for index in range(rng.randint(1, 5)):
                shared = "ctx%d\n" % index
                ours = "".join("o%d\n" % rng.randint(0, 3) for _ in range(rng.randint(0, 3)))
                theirs = "".join("t%d\n" % rng.randint(0, 3) for _ in range(rng.randint(0, 3)))
                text.append(
                    shared
                    + "<<<<<<< ours\n"
                    + ours
                    + "||||||| base\n=======\n"
                    + theirs
                    + ">>>>>>> theirs\n"
                )
                gold.append(
                    shared
                    + rng.choice([ours, theirs, ours + theirs, theirs + ours])
                )
            segments = bc.parse_conflicted("".join(text), "ours", "theirs")
            self.assertEqual(bc.classify(segments, "".join(gold)), "trivial")
            self.assertEqual(
                bc.classify(segments, "".join(gold) + "extra\n"), "semantic"
            )

    def test_unterminated_markers_are_rejected(self):
        with self.assertRaises(bc.Skip):
            bc.parse_conflicted("<<<<<<< ours\nx\n", "ours", "theirs")


class LabelTests(unittest.TestCase):
    def test_languages_by_name(self):
        cases = {
            "src/a.rs": "rust",
            "a.py": "python",
            "a.tsx": "typescript",
            "a.mjs": "javascript",
            "Cargo.toml": "toml",
            ".github/workflows/x.yml": "yaml",
            "README.md": "markdown",
            "flake.nix": "nix",
            "Dockerfile": "dockerfile",
            "x.secretext": "other",
        }
        for path, language in cases.items():
            self.assertEqual(bc.language_of(path), language, path)

    def test_github_slugs(self):
        for url in [
            "https://github.com/o/r",
            "https://github.com/o/r.git",
            "git@github.com:o/r.git",
            "ssh://git@github.com/o/r.git",
        ]:
            self.assertEqual(bc.github_slug(url), "o/r", url)
        for url in [
            "/somewhere/local",
            "https://gitlab.com/o/r.git",
            "https://github.com.evil.invalid/o/r",
            "https://token@github.com/o/r",
            "alias:o/r",
        ]:
            self.assertIsNone(bc.github_slug(url), url)


class VisibilityTests(Temp):
    def verdict(self, remotes, repos):
        repo = make_repo(self.tmp, "r%d" % len(list(self.tmp.iterdir())))
        for name, url in remotes.items():
            git(repo, "remote", "add", name, url)
        return bc.source_info(repo, FakeGh(repos))["public"]

    def test_public_only_when_every_remote_is_verified(self):
        public = {"o/a": {}, "o/b": {}, "o/p": {"private": "true"}, "o/w": {"private": ""}}
        gh = "https://github.com/"
        self.assertTrue(self.verdict({"origin": gh + "o/a"}, public))
        self.assertTrue(
            self.verdict({"origin": gh + "o/a", "up": gh + "o/b"}, public)
        )
        for remotes in [
            {},
            {"origin": gh + "o/p"},
            {"origin": gh + "o/w"},
            {"origin": gh + "o/unknown"},
            {"origin": gh + "o/a", "up": gh + "o/p"},
            {"origin": gh + "o/a", "up": "/local/path"},
        ]:
            self.assertFalse(self.verdict(remotes, public), remotes)

    def test_private_push_url_makes_the_source_private(self):
        repo = make_repo(self.tmp, "push", "https://github.com/o/a")
        git(repo, "config", "remote.origin.pushurl", "https://github.com/o/p")
        gh = FakeGh({"o/a": {}, "o/p": {"private": "true"}})
        self.assertFalse(bc.source_info(repo, gh)["public"])


class Sources(Temp):
    def build(self, sources, gh):
        return bc.build(sources, self.local, gh)

    def public_repo(self, name="pubrepo"):
        return make_repo(self.tmp / "code", name, "https://github.com/me/" + name)

    def private_repo(self, name="zzhidden-proj"):
        return make_repo(self.tmp / "code", name, "https://github.com/me/" + name)

    def gh(self, **extra):
        repos = {
            "me/pubrepo": {},
            "me/zzhidden-proj": {"private": "true"},
        }
        repos.update(extra)
        return FakeGh(repos)

    def cases(self, tier):
        return [
            json.loads(p.read_text())
            for p in sorted((self.local / tier).glob("*/case.json"))
        ]



class BuildTests(Sources):
    def test_keeps_only_conflicting_merges_and_labels_them(self):
        repo = self.public_repo()
        conflicting = simple_merge(repo, "src/lib.rs", "c1")
        make_merge(
            repo,
            {"a.py": "a\n", "b.py": "b\n"},
            {"a.py": "a2\n"},
            {"b.py": "b2\n"},
            {},
            "clean",
        )
        semantic = simple_merge(repo, "x.py", "c2", resolved="head\nrewritten\ntail\n")
        report = self.build([repo], self.gh())
        found = {c["source"]["merge"]: c for c in self.cases("public")}
        self.assertEqual(set(found), {conflicting, semantic})
        first = found[conflicting]
        self.assertEqual(first["class"], "trivial")
        self.assertEqual(first["language"], "rust")
        self.assertEqual(first["size"], {"files": 1, "hunks": 1})
        self.assertEqual(found[semantic]["class"], "semantic")
        self.assertEqual(report["cases"], 2)
        self.assertEqual(self.cases("private"), [])

    def test_identical_conflicts_are_kept_once(self):
        repo = self.public_repo()
        for tag in ["d1", "d2"]:
            make_merge(
                repo,
                {"a.rs": "x\n"},
                {"a.rs": "o\n"},
                {"a.rs": "t\n"},
                {"a.rs": "o\nt\n"},
                tag,
            )
        report = self.build([repo], self.gh())
        self.assertEqual(report["cases"], 1)
        self.assertEqual(report["skipped"], {"duplicate": 1})

    def test_edits_outside_conflicted_files_are_semantic(self):
        repo = self.public_repo()
        make_merge(
            repo,
            {"a.rs": "x\n", "b.rs": "b\n"},
            {"a.rs": "o\n"},
            {"a.rs": "t\n"},
            {"a.rs": "o\n", "b.rs": "also edited\n"},
            "evil",
        )
        self.build([repo], self.gh())
        (case,) = self.cases("public")
        self.assertEqual(case["class"], "semantic")
        self.assertTrue(case["edits_outside_conflicts"])

    def test_unsupported_conflicts_are_skipped_with_reasons(self):
        repo = self.public_repo()
        make_merge(repo, {"m.rs": "x\n"}, {"m.rs": None}, {"m.rs": "y\n"}, {"m.rs": "y\n"}, "moddel")
        make_merge(repo, {"b.bin": b"\0a"}, {"b.bin": b"\0b"}, {"b.bin": b"\0c"}, {"b.bin": b"\0b"}, "bin")
        simple_merge(repo, "Cargo.lock", "lock")
        simple_merge(repo, "g.rs", "markers", resolved="<<<<<<< x\na\n=======\nb\n>>>>>>> y\n")
        for index, name in enumerate(["badge.svg", "x.min.js", "t.snap"]):
            simple_merge(repo, name, "gen%d" % index)
        report = self.build([repo], self.gh())
        self.assertEqual(report["cases"], 0)
        self.assertEqual(sum(report["skipped"].values()), 7)
        self.assertEqual(report["skipped"]["generated"], 4)

    def test_source_clone_is_untouched_and_its_code_never_runs(self):
        repo = self.public_repo()
        simple_merge(repo, "a.rs", "c1")
        sentinel = self.tmp / "ran"
        hook = "#!/bin/sh\ntouch '%s'\nexit 1\n" % sentinel
        for name in ["post-checkout", "reference-transaction", "pre-merge-commit", "post-merge"]:
            path = repo / ".git" / "hooks" / name
            path.parent.mkdir(exist_ok=True)
            path.write_text(hook)
            path.chmod(0o755)
        git(repo, "config", "merge.evil.driver", "touch '%s'" % sentinel)
        git(repo, "config", "core.fsmonitor", "touch '%s'" % sentinel)
        (repo / ".git" / "info").mkdir(exist_ok=True)
        (repo / ".git" / "info" / "attributes").write_text("* merge=evil\n")
        before = snapshot(repo)
        report = self.build([repo], self.gh())
        self.assertEqual(report["cases"], 1)
        self.assertEqual(snapshot(repo), before)
        self.assertFalse(sentinel.exists())

    def test_inherited_git_environment_is_ignored(self):
        repo = self.public_repo()
        simple_merge(repo, "a.rs", "c1")
        decoy = self.tmp / "decoy-index"
        os.environ["GIT_DIR"] = str(self.tmp / "nowhere")
        os.environ["GIT_INDEX_FILE"] = str(decoy)
        self.addCleanup(os.environ.pop, "GIT_DIR", None)
        self.addCleanup(os.environ.pop, "GIT_INDEX_FILE", None)
        self.assertEqual(self.build([repo], self.gh())["cases"], 1)
        self.assertFalse(decoy.exists())

    def test_local_directory_is_owner_only(self):
        self.local.mkdir(mode=0o755)
        repo = self.private_repo()
        simple_merge(repo, "a.rs", "c1")
        self.build([repo], self.gh())
        self.assertEqual(stat.S_IMODE(self.local.stat().st_mode), 0o700)
        for path in self.local.rglob("*"):
            self.assertEqual(stat.S_IMODE(path.stat().st_mode) & 0o077, 0, path)

    def test_private_cases_get_keyed_opaque_ids(self):
        repo = self.private_repo()
        sha = simple_merge(repo, "a.rs", "c1")
        self.build([repo], self.gh())
        (case,) = self.cases("private")
        self.assertEqual(self.cases("public"), [])
        self.assertRegex(case["id"], r"^conflict-p-[0-9a-f]{24}$")
        self.assertNotIn(sha[:8], case["id"])
        self.assertEqual(case["visibility"], "private")
        self.assertEqual(list((self.local / "private").rglob("gold")), [])
        first = case["id"]
        self.build([repo], self.gh())
        self.assertEqual(self.cases("private")[0]["id"], first)
        (self.local / "hmac.key").unlink()
        self.build([repo], self.gh())
        self.assertNotEqual(self.cases("private")[0]["id"], first)

    def test_unpublished_merges_of_public_sources_are_private(self):
        repo = self.public_repo()
        published = simple_merge(repo, "a.rs", "c1")
        local_only = simple_merge(repo, "b.rs", "c2", publish=False)
        self.build([repo], self.gh())
        self.assertEqual(
            [c["source"]["merge"] for c in self.cases("public")], [published]
        )
        self.assertEqual(
            [c["source"]["merge"] for c in self.cases("private")], [local_only]
        )

    def test_unknown_visibility_is_private(self):
        repo = self.public_repo()
        simple_merge(repo, "a.rs", "c1")
        self.build([repo], FakeGh({}))
        self.assertEqual(self.cases("public"), [])
        self.assertEqual(len(self.cases("private")), 1)

    def test_replay_scratch_space_is_owner_only_and_removed(self):
        repo = self.public_repo()
        local = bc.ensure_local(self.local)
        with bc.throwaway(local, repo / ".git") as location:
            scratch = Path(location[1])
            for path in [scratch, *scratch.rglob("*")]:
                self.assertEqual(stat.S_IMODE(path.stat().st_mode) & 0o077, 0, path)
        self.assertEqual(list((local / "tmp").iterdir()), [])

    def test_termination_removes_replay_scratch_space(self):
        repo = self.public_repo()
        program = "\n".join(
            [
                "import importlib.util, os, signal, sys",
                "spec = importlib.util.spec_from_file_location('b', sys.argv[1])",
                "b = importlib.util.module_from_spec(spec)",
                "sys.dont_write_bytecode = True",
                "spec.loader.exec_module(b)",
                "def interrupted(paths, local, **kwargs):",
                "    local = b.ensure_local(local)",
                "    with b.throwaway(local, b.Path(sys.argv[3])):",
                "        os.kill(os.getpid(), signal.SIGTERM)",
                "b.build = interrupted",
                "b.main(['--local-dir', sys.argv[2], 'build', 'x'])",
            ]
        )
        done = subprocess.run(
            [sys.executable, "-I", "-c", program, str(SCRIPT), str(self.local), str(repo / ".git")]
        )
        self.assertEqual(done.returncode, 143)
        self.assertEqual(list((self.local / "tmp").iterdir()), [])

    def test_materialize_writes_every_version(self):
        repo = self.private_repo()
        simple_merge(repo, "src/a.rs", "c1")
        self.build([repo], self.gh())
        (case,) = self.cases("private")
        out = bc.materialize(self.local, case["id"])
        self.assertTrue(str(out).startswith(str(self.local)))
        files = out / "files" / "0"
        self.assertEqual((files / "base").read_text(), "head\ntail\n")
        self.assertIn("ours value_c1", (files / "ours").read_text())
        self.assertIn("theirs value_c1", (files / "theirs").read_text())
        text = (files / "conflicted").read_text()
        for marker in ["<<<<<<< ours\n", "||||||| base\n", ">>>>>>> theirs\n"]:
            self.assertIn(marker, text)
        self.assertNotIn(case["source"]["merge"], text)
        self.assertIn("theirs value_c1", (files / "gold").read_text())
        manifest = json.loads((out / "case.json").read_text())
        self.assertNotIn("terms", manifest)

    def test_private_material_cannot_leave_the_local_directory(self):
        repo = self.private_repo()
        simple_merge(repo, "a.rs", "c1")
        self.build([repo], self.gh())
        (case,) = self.cases("private")
        for target in [self.tmp / "out", self.local / ".." / "out"]:
            with self.assertRaises(bc.Refused):
                bc.materialize(self.local, case["id"], target)
        self.assertFalse((self.tmp / "out").exists())

    def test_add_add_conflicts_have_an_empty_base(self):
        repo = self.public_repo()
        make_merge(repo, {}, {"n.py": "o\n"}, {"n.py": "t\n"}, {"n.py": "o\nt\n"}, "addadd")
        self.build([repo], self.gh())
        (case,) = self.cases("public")
        self.assertTrue(case["files"][0]["add_add"])
        out = bc.materialize(self.local, case["id"])
        self.assertEqual((out / "files" / "0" / "base").read_bytes(), b"")

    def test_crlf_files_keep_their_line_endings(self):
        repo = self.public_repo()
        make_merge(
            repo,
            {"w.py": b"a\r\nz\r\n"},
            {"w.py": b"a\r\no\r\nz\r\n"},
            {"w.py": b"a\r\nt\r\nz\r\n"},
            {"w.py": b"a\r\no\r\nt\r\nz\r\n"},
            "crlf",
        )
        self.build([repo], self.gh())
        (case,) = self.cases("public")
        self.assertEqual(case["class"], "trivial")
        out = bc.materialize(self.local, case["id"])
        self.assertEqual(
            (out / "files" / "0" / "conflicted").read_bytes(),
            b"a\r\n<<<<<<< ours\r\no\r\n||||||| base\r\n=======\r\n"
            b"t\r\n>>>>>>> theirs\r\nz\r\n",
        )

    def test_export_carries_only_safe_fields(self):
        public = self.public_repo()
        private = self.private_repo()
        simple_merge(public, "a.rs", "c1")
        simple_merge(private, "deep/secret_area/module_name.py", "c2")
        self.build([public, private], self.gh())
        (case,) = self.cases("private")
        rows = bc.export_rows(self.local, {case["id"]: "refused"})
        self.assertEqual(len(rows), 2)
        for row in rows:
            self.assertEqual(set(row), {"id", "language", "size", "class", "outcome"})
        outcomes = {row["id"]: row["outcome"] for row in rows}
        self.assertEqual(outcomes[case["id"]], "refused")
        self.assertIn(None, outcomes.values())
        text = json.dumps(rows)
        for secret in ["zzhidden", "secret_area", "module_name", case["source"]["merge"][:10]]:
            self.assertNotIn(secret, text)
        with self.assertRaises(bc.Refused):
            bc.export_rows(self.local, {case["id"]: "free text"})


class PublishTests(Sources):
    def publish(self, gh=None, **kwargs):
        return bc.publish(self.local, self.root, gh or self.gh(), **kwargs)

    def published(self):
        return sorted((self.root / "evals" / "cases").glob("conflict-*"))

    def test_commits_only_public_cases(self):
        public = self.public_repo()
        private = self.private_repo()
        sha = simple_merge(public, "a.rs", "c1")
        simple_merge(private, "b.rs", "c2")
        self.build([public, private], self.gh())
        report = self.publish()
        (case_dir,) = self.published()
        self.assertEqual(case_dir.name, "conflict-me-pubrepo-" + sha[:12])
        case = json.loads((case_dir / "case.json").read_text())
        self.assertEqual(
            case["source"],
            {
                "repo": "me/pubrepo",
                "merge": sha,
                "parents": case["source"]["parents"],
                "license": "MIT",
            },
        )
        self.assertNotIn(str(self.tmp), (case_dir / "case.json").read_text())
        self.assertTrue((case_dir / "files" / "0" / "gold").is_file())
        self.assertTrue(
            (self.root / "evals" / "conflict-licenses" / "me__pubrepo" / "LICENSE").is_file()
        )
        self.assertEqual(report["published"], 1)
        self.assertEqual(bc.leak_scan(self.root, self.local), [])

    def test_publish_reverifies_and_fails_closed(self):
        public = self.public_repo()
        simple_merge(public, "a.rs", "c1")
        self.build([public], self.gh())
        for gh in [
            FakeGh({}),
            FakeGh({"me/pubrepo": {"private": "true"}}),
            FakeGh({"me/pubrepo": {}}, commits=False),
            FakeGh({"me/pubrepo": {"license": ""}}),
            FakeGh({"me/pubrepo": {"license": "GPL-3.0"}}),
        ]:
            self.assertEqual(self.publish(gh)["published"], 0)
            self.assertEqual(self.published(), [])
        self.assertEqual(self.publish(owners=["someone-else"])["published"], 0)
        self.assertEqual(self.publish(owners=["me"])["published"], 1)

    def test_forks_are_published_only_on_request(self):
        public = self.public_repo()
        simple_merge(public, "a.rs", "c1")
        self.build([public], self.gh())
        for fork in ["true", ""]:
            gh = FakeGh({"me/pubrepo": {"fork": fork}})
            self.assertEqual(self.publish(gh)["published"], 0)
        gh = FakeGh({"me/pubrepo": {"fork": "true"}})
        self.assertEqual(self.publish(gh, allow_forks=True)["published"], 1)

    def test_unrecognised_languages_only_fill_leftover_places(self):
        repo = self.public_repo()
        for index, name in enumerate(["a.zzz", "b.rs", "c.rs", "d.py"]):
            simple_merge(repo, name, "t%d" % index)
        self.build([repo], self.gh())
        for limit, expected in [
            (3, ["python", "rust", "rust"]),
            (4, ["other", "python", "rust", "rust"]),
        ]:
            self.publish(max_trivial=limit)
            languages = [
                json.loads((d / "case.json").read_text())["language"]
                for d in self.published()
            ]
            self.assertEqual(sorted(languages), expected)

    def test_public_case_mentioning_a_private_source_is_withheld(self):
        public = self.public_repo()
        private = self.private_repo()
        simple_merge(public, "a.rs", "c1", line="see zzhidden-proj docs")
        simple_merge(public, "b.rs", "c2")
        simple_merge(private, "c.rs", "c3")
        self.build([public, private], self.gh())
        report = self.publish()
        self.assertEqual(report["published"], 1)
        self.assertEqual(report["withheld_for_leaks"], 1)

    def test_selection_balances_languages_and_respects_limits(self):
        repo = self.public_repo()
        for index, name in enumerate(["a.rs", "b.rs", "c.rs", "d.py", "e.toml", "f.md"]):
            simple_merge(repo, name, "t%d" % index)
        simple_merge(repo, "s.rs", "s1", resolved="head\nnew\ntail\n")
        self.build([repo], self.gh())
        self.publish(max_trivial=4, max_semantic=0)
        languages = [
            json.loads((d / "case.json").read_text())["language"]
            for d in self.published()
        ]
        self.assertEqual(sorted(languages), ["markdown", "python", "rust", "toml"])
        self.publish(max_trivial=0, max_semantic=5)
        self.assertEqual(len(self.published()), 1)


class LeakScanTests(Temp):
    def artifact(self, relative, text):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def case(self, **overrides):
        case = {
            "schema": 1,
            "id": "conflict-me-r-0123456789ab",
            "visibility": "public",
            "language": "rust",
            "languages": ["rust"],
            "size": {"files": 1, "hunks": 1},
            "class": "trivial",
            "edits_outside_conflicts": False,
            "source": {
                "repo": "me/r",
                "merge": "0" * 40,
                "parents": ["1" * 40, "2" * 40],
                "license": "MIT",
            },
            "files": [
                {"path": "a.rs", "dir": "files/0", "language": "rust", "hunks": 1, "add_add": False}
            ],
        }
        case.update(overrides)
        return case

    def put_case(self, case, name="conflict-me-r-0123456789ab"):
        self.artifact("evals/cases/%s/case.json" % name, json.dumps(case))
        for version in bc.VERSIONS:
            self.artifact("evals/cases/%s/files/0/%s" % (name, version), "x\n")

    def private_local(self):
        repo = make_repo(self.tmp / "code", "zzhidden-proj", "https://github.com/acme-zz/zzhidden-proj")
        self.secret_line = "let confidential_total = compute_the_confidential_total(input);"
        sha = simple_merge(
            repo, "internal/billing/ledger_rules.rs", "c1", line=self.secret_line
        )
        bc.build([repo], self.local, FakeGh({"acme-zz/zzhidden-proj": {"private": "true"}}))
        return sha

    def scan(self, local=None):
        return bc.leak_scan(self.root, local or self.local)

    def test_empty_tree_and_missing_local_dir_pass(self):
        self.assertEqual(self.scan(), [])

    def test_valid_public_case_passes_without_local_dir(self):
        self.put_case(self.case())
        self.assertEqual(self.scan(), [])

    def test_generic_rules(self):
        bad = {
            "private tier": self.case(visibility="private"),
            "opaque id": self.case(id="conflict-p-" + "a" * 24),
            "extra key": self.case(note="x"),
            "licence": self.case(source=dict(self.case()["source"], license="NONE")),
            "local path": self.case(source=dict(self.case()["source"], path="/x")),
        }
        for label, case in bad.items():
            self.put_case(case)
            self.assertNotEqual(self.scan(), [], label)
        self.put_case(self.case())
        self.assertEqual(self.scan(), [])
        self.artifact("evals/cases/conflict-me-r-0123456789ab/notes", "x")
        self.assertNotEqual(self.scan(), [])

    def test_generic_secret_patterns(self):
        for text in [
            "-----BEGIN " + "OPENSSH PRIVATE KEY-----",
            "gh" + "p_" + "A1b2" * 9,
            "sk-" + "ant-" + "a1B2" * 8,
            "AKIA" + "ABCDEFGHIJKLMNOP",
            "/ho" + "me/somebody/code/thing",
            "~/.local/share/x /Us" + "ers/somebody/notes",
        ]:
            self.put_case(self.case())
            self.artifact("evals/cases/conflict-me-r-0123456789ab/files/0/gold", text)
            self.assertNotEqual(self.scan(), [], text[:6])

    def test_scorecard_rows_are_restricted(self):
        row = {
            "id": "conflict-p-" + "a" * 24,
            "language": "rust",
            "size": {"files": 1, "hunks": 2},
            "class": "trivial",
            "outcome": "resolved",
        }
        target = "evals/scorecards/conflict-corpus.jsonl"
        self.artifact(target, json.dumps(row) + "\n")
        self.assertEqual(self.scan(), [])
        for bad in [
            dict(row, repo="x/y"),
            dict(row, language="a free string"),
            dict(row, size={"files": 1, "hunks": 1, "path": "a"}),
            dict(row, outcome="a free string"),
            dict(row, id="conflict-me-secret"),
        ]:
            self.artifact(target, json.dumps(bad) + "\n")
            self.assertNotEqual(self.scan(), [], bad)

    def test_private_terms_are_caught_everywhere(self):
        sha = self.private_local()
        for text in [
            "mentions zzhidden-proj here",
            "mentions ZZHidden_Proj here",
            "owner acme-zz",
            "touches internal/billing/ledger_rules.rs",
            "commit " + sha[:12],
            "short " + sha[:8],
            "    ours " + self.secret_line,
        ]:
            for target in [
                "evals/scorecards/index.jsonl",
                "docs/conflict-cases.md",
                "scripts/conflicts/notes.txt",
            ]:
                self.artifact(target, text + "\n")
                findings = self.scan()
                self.assertTrue(any("denylist" in f for f in findings), (text, target))
                self.assertNotIn("zzhidden", " ".join(findings).lower())
                if not target.endswith(".jsonl"):
                    self.assertEqual(self.scan(self.tmp / "absent"), [])
                (self.root / target).unlink()
        self.assertEqual(self.scan(), [])

    def test_private_terms_in_file_names_are_caught(self):
        self.private_local()
        self.artifact("scripts/conflicts/zzhidden-proj.txt", "x")
        self.assertNotEqual(self.scan(), [])

    def test_manual_denylist_and_generic_names(self):
        self.private_local()
        (self.local / "denylist.txt").write_text("Nimbus Quartz\n")
        self.artifact("docs/conflict-cases.md", "about nimbus quartz\n")
        self.assertNotEqual(self.scan(), [])
        (self.local / "generic_names.txt").write_text("zzhidden-proj\n")
        self.artifact("docs/conflict-cases.md", "a zzhidden-proj word\n")
        self.assertEqual(self.scan(), [])
        self.artifact("docs/conflict-cases.md", "see acme-zz/zzhidden-proj\n")
        self.assertNotEqual(self.scan(), [])

    def test_corrupt_local_manifest_fails(self):
        self.private_local()
        manifest = next((self.local / "private").glob("*/case.json"))
        manifest.write_text("{")
        self.assertNotEqual(self.scan(), [])

    def test_command_line_exit_status(self):
        self.private_local()
        args = [
            sys.executable,
            "-I",
            str(SCRIPT),
            "--local-dir",
            str(self.local),
            "leak-scan",
            "--repo-root",
            str(self.root),
        ]
        self.assertEqual(subprocess.run(args, stdout=subprocess.DEVNULL).returncode, 0)
        self.artifact("docs/conflict-cases.md", "zzhidden-proj\n")
        done = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.assertEqual(done.returncode, 1)
        self.assertNotIn(b"zzhidden", done.stdout + done.stderr)


if __name__ == "__main__":
    unittest.main()
