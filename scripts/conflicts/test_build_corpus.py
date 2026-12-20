import hashlib
import importlib.util
import json
import os
import random
import shutil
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


MIT_TEXT = (
    "Permission is hereby granted, free of charge, to any person obtaining a copy\n"
    "of this software, to deal in the Software without restriction. The above\n"
    "copyright notice and this permission notice shall be included in all copies.\n"
)
APACHE_TEXT = (
    "Apache License\nVersion 2.0, January 2004\n"
    "TERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION\n"
)
BSD2_TEXT = (
    "Redistribution and use in source and binary forms, with or without\n"
    "modification, are permitted provided that the following conditions are met:\n"
)
ISC_GRANT = (
    "Permission to use, copy, modify, and/or distribute this software for any\n"
    "purpose with or without fee is hereby granted"
)
GPL_TEXT = "GNU GENERAL PUBLIC LICENSE\nVersion 3, 29 June 2007\n"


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
    commit(repo, {"LICENSE": MIT_TEXT}, "init")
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


class FakeRemotes:
    def __init__(self, repos, rewind=None):
        self.repos = repos
        self.rewind = rewind or {}
        self.cloned = []

    def __call__(self, slug, dest):
        self.cloned.append(slug)
        source = self.repos.get(slug.lower())
        if source is None:
            raise bc.Refused("no such remote")
        Path(dest).mkdir(parents=True)
        git(dest, "init", "-q", "--bare")
        git(dest, "fetch", "-q", str(source), "+refs/remotes/origin/*:refs/heads/*")
        if slug.lower() in self.rewind:
            git(dest, "update-ref", "refs/heads/main", self.rewind[slug.lower()])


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

    def test_context_preserved_allows_any_hunk_content(self):
        segments = bc.parse_conflicted(conflicted("o\n", "t\n", "b\n"), "ours", "theirs")
        for gold in ["a\nz\n", "a\nx\ny\nz\n", "a\no\nz\n"]:
            self.assertTrue(bc.context_preserved(segments, gold), gold)
        for gold in ["a2\no\nz\n", "a\no\nz\nextra\n", "o\nz\n", "a\no\n"]:
            self.assertFalse(bc.context_preserved(segments, gold), gold)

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

    def test_unreadable_remote_definitions_make_the_source_private(self):
        gh = FakeGh({"o/a": {}})
        repo = make_repo(self.tmp, "plain", "https://github.com/o/a")
        self.assertTrue(bc.source_info(repo, gh)["public"])
        legacy = make_repo(self.tmp, "legacy", "https://github.com/o/a")
        (legacy / ".git" / "remotes").mkdir()
        (legacy / ".git" / "remotes" / "old").write_text("URL: https://example.invalid/x\n")
        self.assertFalse(bc.source_info(legacy, gh)["public"])
        rewritten = make_repo(self.tmp, "rewritten", "https://github.com/o/a")
        git(rewritten, "config", "url.https://example.invalid/.insteadOf", "https://github.com/")
        self.assertFalse(bc.source_info(rewritten, gh)["public"])
        urlless = make_repo(self.tmp, "urlless", "https://github.com/o/a")
        git(urlless, "config", "remote.extra.fetch", "+refs/heads/*:refs/remotes/extra/*")
        self.assertFalse(bc.source_info(urlless, gh)["public"])

    def test_remotes_in_the_worktree_config_are_checked(self):
        gh = FakeGh({"o/a": {}, "o/p": {"private": "true"}})
        repo = make_repo(self.tmp, "wt", "https://github.com/o/a")
        git(repo, "config", "extensions.worktreeConfig", "true")
        git(repo, "config", "--worktree", "remote.hidden.url", "https://github.com/o/p")
        self.assertFalse(bc.source_info(repo, gh)["public"])
        linked = self.tmp / "linked"
        git(repo, "worktree", "add", "-q", "-b", "other", str(linked))
        git(repo, "config", "--worktree", "--unset", "remote.hidden.url")
        git(linked, "config", "--worktree", "remote.hidden.url", "https://github.com/o/p")
        self.assertFalse(bc.source_info(linked, gh)["public"])
        self.assertTrue(bc.source_info(repo, gh)["public"])

    def test_private_push_url_makes_the_source_private(self):
        repo = make_repo(self.tmp, "push", "https://github.com/o/a")
        git(repo, "config", "remote.origin.pushurl", "https://github.com/o/p")
        gh = FakeGh({"o/a": {}, "o/p": {"private": "true"}})
        self.assertFalse(bc.source_info(repo, gh)["public"])


class Sources(Temp):
    def setUp(self):
        super().setUp()
        self.remotes = {}

    def build(self, sources, gh):
        return bc.build(sources, self.local, gh)

    def public_repo(self, name="pubrepo"):
        repo = make_repo(self.tmp / "code", name, "https://github.com/me/" + name)
        self.remotes["me/" + name] = repo
        return repo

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

    def test_mirrored_and_parent_swapped_merges_are_kept_once(self):
        repo = self.public_repo()
        for tag, ours, theirs in [("m1", "o", "t"), ("m2", "t", "o")]:
            make_merge(
                repo,
                {"a.rs": "x\n"},
                {"a.rs": ours + "\n"},
                {"a.rs": theirs + "\n"},
                {"a.rs": "o\nt\n"},
                tag,
            )
        make_merge(
            repo,
            {"a.rs": "x\n"},
            {"a.rs": "o\n"},
            {"a.rs": "t\n"},
            {"a.rs": "t\no\n"},
            "m3",
        )
        report = self.build([repo], self.gh())
        self.assertEqual(report["cases"], 2)
        self.assertEqual(report["skipped"], {"duplicate": 1})

    def test_edits_in_other_files_need_outside_edits(self):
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
        self.assertEqual(case["class"], "outside")
        self.assertTrue(case["needs_outside_edits"])
        self.assertNotIn("edits_outside_conflicts", case)

    def test_edits_outside_the_hunks_of_a_conflicted_file_need_outside_edits(self):
        repo = self.public_repo()
        make_merge(
            repo,
            {"a.rs": "head\nx\ntail\n"},
            {"a.rs": "head\no\ntail\n"},
            {"a.rs": "head\nt\ntail\n"},
            {"a.rs": "HEAD\no\ntail\n"},
            "inside",
        )
        make_merge(
            repo,
            {"b.rs": "head\nx\ntail\n"},
            {"b.rs": "head\no\ntail\n"},
            {"b.rs": "head\nt\ntail\n"},
            {"b.rs": "head\nrewritten\ntail\n"},
            "inhunk",
        )
        self.build([repo], self.gh())
        found = {c["files"][0]["path"]: c for c in self.cases("public")}
        self.assertEqual(found["a.rs"]["class"], "outside")
        self.assertTrue(found["a.rs"]["needs_outside_edits"])
        self.assertEqual(found["b.rs"]["class"], "semantic")
        self.assertFalse(found["b.rs"]["needs_outside_edits"])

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

    def test_the_local_directory_cannot_be_a_symlink_or_inside_a_work_tree(self):
        repo = make_repo(self.tmp, "worktree")
        for target in [repo / "inside", repo / "a" / "deeper"]:
            with self.assertRaises(bc.Refused):
                bc.ensure_local(target)
            self.assertFalse(target.exists())
        real = self.tmp / "real"
        real.mkdir()
        link = self.tmp / "link"
        link.symlink_to(real)
        with self.assertRaises(bc.Refused):
            bc.ensure_local(link)
        self.assertEqual(bc.ensure_local(self.tmp / "fresh"), (self.tmp / "fresh").resolve())

    def test_names_shared_with_public_sources_are_not_denied(self):
        public = self.public_repo("sharedname")
        other = make_repo(self.tmp / "elsewhere", "sharedname", "https://github.com/me/hiddenname")
        simple_merge(public, "a.rs", "c1")
        simple_merge(other, "b.rs", "c2")
        gh = FakeGh({"me/sharedname": {}, "me/hiddenname": {"private": "true"}})
        self.build([public, other], gh)
        names = json.loads((self.local / "private_sources.json").read_text())["sources"][0]["names"]
        self.assertIn("me/hiddenname", names)
        self.assertNotIn("sharedname", [n.lower() for n in names])
        self.assertNotIn("me", [n.lower() for n in names])
        self.build([other], gh)
        self.build([public, other], gh)
        names = json.loads((self.local / "private_sources.json").read_text())["sources"][0]["names"]
        self.assertNotIn("sharedname", [n.lower() for n in names])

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
        self.assertFalse((files / "conflicted").exists())
        text = bc.conflict_text(files).decode()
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
            bc.conflict_text(out / "files" / "0"),
            b"a\r\n<<<<<<< ours\r\no\r\n||||||| base\r\n=======\r\n"
            b"t\r\n>>>>>>> theirs\r\nz\r\n",
        )

    def test_long_conflict_markers_in_a_source_or_resolution_are_skipped(self):
        repo = self.public_repo()
        for index, marker in enumerate(["<" * 9, "|" * 9, "=" * 9, ">" * 32]):
            text = "head\n%s nested\ntail\n" % marker
            make_merge(
                repo,
                {"f%d.rs" % index: text},
                {"f%d.rs" % index: text.replace("head", "ours")},
                {"f%d.rs" % index: text.replace("head", "theirs")},
                {"f%d.rs" % index: "head\ntail\n"},
                "src%d" % index,
            )
        simple_merge(repo, "g.rs", "gold", resolved="head\n%s left\ntail\n" % ("<" * 9))
        report = self.build([repo], self.gh())
        self.assertEqual(report["cases"], 0)
        self.assertEqual(report["skipped"], {"markers-in-source": 4, "gold-has-markers": 1})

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
    def publish(self, gh=None, clone=None, **kwargs):
        clone = clone or FakeRemotes(self.remotes)
        return bc.publish(self.local, self.root, gh or self.gh(), clone=clone, **kwargs)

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
        self.assertFalse((case_dir / "files" / "0" / "conflicted").exists())
        self.assertEqual(case["needs_outside_edits"], False)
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
        ]:
            self.assertEqual(self.publish(gh)["published"], 0)
            self.assertEqual(self.published(), [])
        self.assertEqual(self.publish(owners=["someone-else"])["published"], 0)
        self.assertEqual(self.publish(owners=["me"])["published"], 1)

    def test_a_merge_is_published_only_if_a_fresh_clone_of_the_remote_has_it(self):
        public = self.public_repo()
        early = simple_merge(public, "a.rs", "c1")
        late = simple_merge(public, "b.rs", "c2")
        self.build([public], self.gh())
        self.assertEqual(len(self.cases("public")), 2)
        remotes = FakeRemotes(self.remotes, rewind={"me/pubrepo": early})
        report = self.publish(clone=remotes)
        self.assertEqual(report["published"], 1)
        self.assertEqual(report["not_published"], 1)
        (case_dir,) = self.published()
        self.assertTrue(case_dir.name.endswith(early[:12]))
        self.assertNotIn(late[:12], case_dir.name)
        self.assertEqual(remotes.cloned, ["me/pubrepo"])
        self.assertEqual(self.publish(clone=FakeRemotes({}))["published"], 0)

    def test_nothing_is_deleted_before_the_new_set_is_verified(self):
        public = self.public_repo()
        simple_merge(public, "a.rs", "c1")
        self.build([public], self.gh())
        self.assertEqual(self.publish()["published"], 1)
        before = snapshot(self.root)
        for gh in [FakeGh({}), FakeGh({"me/pubrepo": {"private": "true"}})]:
            report = self.publish(gh)
            self.assertEqual(report["published"], 0)
            self.assertEqual(report["kept_existing"], 1)
            self.assertEqual(snapshot(self.root), before)
        self.assertEqual(self.publish(clone=FakeRemotes({}))["published"], 0)
        self.assertEqual(snapshot(self.root), before)

    def test_licence_comes_from_the_tree_when_it_declares_one(self):
        public = self.public_repo()
        make_merge(
            public,
            {"Cargo.toml": 'license = "MIT OR Apache-2.0"\n', "a.rs": "x\n"},
            {"a.rs": "o\n"},
            {"a.rs": "t\n"},
            {"a.rs": "o\nt\n"},
            "dual",
        )
        self.build([public], self.gh())
        gh = FakeGh({"me/pubrepo": {"license": "MIT"}})
        self.assertEqual(self.publish(gh)["published"], 1)
        (case_dir,) = self.published()
        case = json.loads((case_dir / "case.json").read_text())
        self.assertEqual(case["source"]["license"], "MIT OR Apache-2.0")

    def licence_case(self, name, files, path="a.rs", sides=None):
        public = self.public_repo(name)
        text, ours, theirs, gold = sides or ("x\n", "o\n", "t\n", "o\nt\n")
        base = {"LICENSE": None, path: text}
        base.update(files)
        make_merge(public, base, {path: ours}, {path: theirs}, {path: gold}, "lic")
        gh = FakeGh({"me/" + name: {"license": "MIT"}})
        self.local = self.tmp / ("local-" + name)
        self.root = self.tmp / ("root-" + name)
        self.root.mkdir()
        self.build([public], gh)
        report = self.publish(gh)
        licences = [
            json.loads((d / "case.json").read_text())["source"]["license"]
            for d in self.published()
        ]
        return report, licences, gh

    def test_every_term_of_a_declared_expression_must_be_allowed(self):
        for index, (line, expected) in enumerate([
            ('license = "MIT OR Apache-2.0"', ["MIT OR Apache-2.0"]),
            ("license = 'BSD-3-Clause' # ok", ["BSD-3-Clause"]),
            ('license = "MIT OR GPL-3.0"', []),
            ('license = "MIT AND Apache-2.0"', []),
            ('license = "MIT WITH Exception"', []),
            ('license = "GPL-3.0-only"', []),
            ("license = 'AGPL-3.0'", []),
            ('license = "LicenseRef-Proprietary"', []),
            ('license = "MIT/Apache-2.0"', []),
            ('license = ""', []),
            ("license = 7", []),
        ]):
            report, licences, _ = self.licence_case(
                "expr%d" % index,
                {"LICENSE": MIT_TEXT, "Cargo.toml": "[package]\n" + line + "\n"},
            )
            self.assertEqual(licences, expected, line)
            self.assertEqual(report["licence_not_permissive"], 1 - len(expected), line)

    def test_other_manifests_and_nested_directories_can_veto(self):
        for index, (files, path) in enumerate([
            ({"package.json": '{"license": "GPL-3.0"}'}, "a.rs"),
            ({"package.json": '{"licenses": [{"type": "MIT"}]}'}, "a.rs"),
            ({"package.json": "{"}, "a.rs"),
            ({"pyproject.toml": '[project]\nlicense = {text = "GPL"}\n'}, "a.rs"),
            ({"sub/Cargo.toml": '[package]\nlicense = "GPL-3.0"\n'}, "sub/src/a.rs"),
            ({"sub/COPYING": GPL_TEXT}, "sub/src/a.rs"),
        ]):
            report, licences, _ = self.licence_case(
                "veto%d" % index, dict(files, LICENSE=MIT_TEXT), path
            )
            self.assertEqual(licences, [], files)
            self.assertEqual(report["licence_not_permissive"], 1, files)

    def test_inherited_and_permissive_nested_declarations_are_accepted(self):
        report, licences, _ = self.licence_case(
            "inherit",
            {
                "LICENSE": MIT_TEXT,
                "Cargo.toml": '[workspace.package]\nlicense = "MIT"\n',
                "sub/Cargo.toml": "[package]\nlicense.workspace = true\n",
                "sub/other/Cargo.toml": "[package]\nlicense = { workspace = true }\n",
                "sub/package.json": '{"name": "x"}',
            },
            "sub/other/a.rs",
        )
        self.assertEqual(licences, ["MIT"])

    def test_the_licence_is_read_from_the_tree_never_from_the_host(self):
        public = self.public_repo()
        simple_merge(public, "a.rs", "c1")
        self.build([public], self.gh())
        for answer in ["GPL-3.0", "", "Apache-2.0"]:
            gh = FakeGh({"me/pubrepo": {"license": answer}})
            self.assertEqual(self.publish(gh)["published"], 1, answer)
            self.assertFalse([c for c in gh.calls if ".license.spdx_id" in c])
            (case_dir,) = self.published()
            case = json.loads((case_dir / "case.json").read_text())
            self.assertEqual(case["source"]["license"], "MIT")

    def test_licence_files_are_identified_by_their_text(self):
        for index, (files, expected) in enumerate([
            ({"LICENSE": MIT_TEXT}, ["MIT"]),
            ({"COPYING": APACHE_TEXT}, ["Apache-2.0"]),
            ({"LICENCE": BSD2_TEXT}, ["BSD-2-Clause"]),
            ({"LICENSE": BSD2_TEXT + "Neither the name of the owner\n"}, ["BSD-3-Clause"]),
            ({"LICENSE": ISC_GRANT + ", provided that the above\n"}, ["ISC"]),
            ({"LICENSE": ISC_GRANT + ".\n"}, ["0BSD"]),
            (
                {"UNLICENSE": "This is free and unencumbered software released into the public domain.\n"},
                ["Unlicense"],
            ),
            ({"LICENSE": "CC0 1.0 Universal\n"}, ["CC0-1.0"]),
            ({"LICENSE-MIT": MIT_TEXT, "LICENSE-APACHE": APACHE_TEXT}, ["MIT OR Apache-2.0"]),
            ({"LICENSE": MIT_TEXT, "LICENSE-MIT": MIT_TEXT}, ["MIT"]),
            ({"LICENSE": MIT_TEXT, "COPYING": APACHE_TEXT}, []),
            ({"LICENSE": "All rights reserved.\n"}, []),
            ({"LICENSE": MIT_TEXT + APACHE_TEXT}, []),
            ({"LICENSE": MIT_TEXT + "Commons Clause\n"}, []),
            ({"LICENSE": MIT_TEXT, "COPYING": GPL_TEXT}, []),
            ({"LICENSE": BSD2_TEXT + "All advertising materials mentioning\n"}, []),
        ]):
            _, licences, _ = self.licence_case("text%d" % index, files)
            self.assertEqual(licences, expected, files)

    def test_a_symlinked_licence_file_is_not_trusted(self):
        public = self.public_repo()
        (public / "COPYING").symlink_to("LICENSE")
        commit(public, {}, "link")
        simple_merge(public, "a.rs", "c1")
        self.build([public], self.gh())
        report = self.publish()
        self.assertEqual(report["published"], 0)
        self.assertEqual(report["licence_not_permissive"], 1)

    def test_a_notice_alone_is_not_a_licence(self):
        report, licences, _ = self.licence_case("notice", {"NOTICE": MIT_TEXT})
        self.assertEqual(licences, [])
        self.assertEqual(report["no_licence_at_merge"], 1)

    def test_a_notice_is_kept_next_to_the_licence(self):
        _, licences, _ = self.licence_case("kept", {"LICENSE": MIT_TEXT, "NOTICE": "n\n"})
        self.assertEqual(licences, ["MIT"])
        self.assertTrue(
            (self.root / "evals" / "conflict-licenses" / "me__kept" / "NOTICE").is_file()
        )

    def test_a_merge_that_predates_any_licence_file_is_not_published(self):
        public = self.public_repo()
        make_merge(
            public,
            {"LICENSE": None, "a.rs": "x\n"},
            {"a.rs": "o\n"},
            {"a.rs": "t\n"},
            {"a.rs": "o\nt\n"},
            "bare",
        )
        self.build([public], self.gh())
        report = self.publish()
        self.assertEqual(report["published"], 0)
        self.assertEqual(report["no_licence_at_merge"], 1)

    def assert_rejected(self, files, path="a.rs", sides=None):
        files = dict({"LICENSE": MIT_TEXT}, **files)
        report, licences, _ = self.licence_case("gate", files, path, sides)
        self.assertEqual(licences, [])
        self.assertEqual(report["licence_not_permissive"], 1)

    def assert_spdx_rejected(self, index):
        sides = ["x\n", "o\n", "t\n", "o\nt\n"]
        sides[index] = "// SPDX-License-Identifier: GPL-3.0-only\n" + sides[index]
        self.assert_rejected({}, sides=sides)

    def test_a_quoted_licence_key_is_rejected(self):
        self.assert_rejected({'Cargo.toml': '[package]\n"license" = "GPL-3.0"\n'})

    def test_an_inline_table_licence_is_rejected(self):
        self.assert_rejected({'Cargo.toml': 'package = { name = "x", license = "GPL-3.0" }\n'})

    def test_a_dotted_licence_key_is_rejected(self):
        self.assert_rejected({'Cargo.toml': 'package.license = "GPL-3.0"\n'})

    def test_a_cargo_licence_file_field_is_rejected(self):
        self.assert_rejected({'Cargo.toml': '[package]\nlicense = "MIT"\nlicense-file = "TERMS"\n'})

    def test_an_inherited_licence_file_field_is_rejected(self):
        self.assert_rejected({'Cargo.toml': '[package]\nlicense-file.workspace = true\n'})

    def test_a_licence_table_header_is_rejected(self):
        self.assert_rejected({'pyproject.toml': '[project.license]\ntext = "GPL-3.0"\n'})

    def test_a_licence_classifier_is_rejected(self):
        self.assert_rejected({'pyproject.toml': '[project]\nclassifiers = [\n  "License :: Other/Proprietary License",\n]\n'})

    def test_a_package_json_licence_file_field_is_rejected(self):
        self.assert_rejected({'package.json': '{"license": "MIT", "licenseFile": "TERMS"}'})

    def test_a_package_json_licence_spelling_is_rejected(self):
        self.assert_rejected({'package.json': '{"licence": "GPL-3.0"}'})

    def test_a_repeated_package_json_licence_key_is_rejected(self):
        self.assert_rejected({'package.json': '{"license": "GPL-3.0", "license": "MIT"}'})

    def test_a_null_package_json_licence_is_rejected(self):
        self.assert_rejected({'package.json': '{"license": null}'})

    def test_a_licences_directory_is_checked(self):
        self.assert_rejected({"LICENSES/GPL-3.0.txt": GPL_TEXT}, 'a.rs')

    def test_a_prefixed_licence_file_name_is_checked(self):
        self.assert_rejected({"GPL-LICENSE": GPL_TEXT}, 'a.rs')

    def test_a_licence_named_file_above_a_conflicted_file_is_checked(self):
        self.assert_rejected({"vendor/THIRD-PARTY-LICENSES.md": "see upstream\n"}, 'vendor/src/a.rs')

    def test_restriction_clauses_added_to_a_permissive_text_are_rejected(self):
        self.assert_rejected({"LICENSE": MIT_TEXT + "No commercial use.\n"}, 'a.rs')

    def test_a_non_permissive_spdx_header_in_base_is_rejected(self):
        self.assert_spdx_rejected(0)

    def test_a_non_permissive_spdx_header_in_ours_is_rejected(self):
        self.assert_spdx_rejected(1)

    def test_a_non_permissive_spdx_header_in_theirs_is_rejected(self):
        self.assert_spdx_rejected(2)

    def test_a_non_permissive_spdx_header_in_gold_is_rejected(self):
        self.assert_spdx_rejected(3)

    def test_permissive_spdx_headers_are_accepted(self):
        header = "/* SPDX-License-Identifier: MIT OR Apache-2.0 */\n"
        sides = [header + text for text in ("x\n", "o\n", "t\n", "o\nt\n")]
        _, licences, _ = self.licence_case("spdx", {"LICENSE": MIT_TEXT}, sides=sides)
        self.assertEqual(licences, ["MIT"])

    def test_a_permissive_licences_directory_is_accepted_and_kept(self):
        files = {"LICENSES/MIT.txt": MIT_TEXT}
        _, licences, _ = self.licence_case("reuse", files)
        self.assertEqual(licences, ["MIT"])
        kept = self.root / "evals" / "conflict-licenses" / "me__reuse" / "LICENSES" / "MIT.txt"
        self.assertTrue(kept.is_file())

    def test_every_remote_owner_must_be_allowed(self):
        public = self.public_repo()
        git(public, "remote", "add", "upstream", "https://github.com/other/pubrepo")
        simple_merge(public, "a.rs", "c1")
        gh = FakeGh({"me/pubrepo": {}, "other/pubrepo": {}})
        self.build([public], gh)
        self.assertEqual(self.publish(gh, owners=["me"])["published"], 0)
        self.assertEqual(self.publish(gh, owners=["other"])["published"], 0)
        self.assertEqual(self.publish(gh, owners=["me", "other"])["published"], 1)

    def test_the_total_size_budget_is_respected(self):
        public = self.public_repo()
        for index in range(4):
            simple_merge(public, "f%d.rs" % index, "t%d" % index, line="x" * 500 + str(index))
        self.build([public], self.gh())
        self.assertEqual(self.publish()["published"], 4)
        report = self.publish(max_total_bytes=5000)
        self.assertEqual(report["published"], 2)
        self.assertEqual(report["over_total_limit"], 2)

    def test_conflicts_that_merge_file_cannot_reproduce_are_not_published(self):
        public = self.public_repo()
        simple_merge(public, "a.rs", "c1")
        self.build([public], self.gh())
        original = bc.merged_conflict
        bc.merged_conflict = lambda base, ours, theirs: b"different"
        self.addCleanup(setattr, bc, "merged_conflict", original)
        report = self.publish()
        self.assertEqual(report["published"], 0)
        self.assertEqual(report["not_reproducible"], 1)

    def test_the_attributes_file_keeps_case_files_byte_exact(self):
        text = (SCRIPT.parents[2] / ".gitattributes").read_text().split("\n")
        self.assertIn("evals/cases/conflict-*/** -text", text)

    def test_the_per_file_size_cap_is_enforced_exactly(self):
        public = self.public_repo()
        simple_merge(public, "a.rs", "c1")
        self.build([public], self.gh())
        largest = len("head\nours value_c1\ntheirs value_c1\ntail\n")
        report = self.publish(max_file_bytes=largest - 1)
        self.assertEqual(report["published"], 0)
        self.assertEqual(report["over_size_limit"], 1)
        self.assertEqual(self.published(), [])
        report = self.publish(max_file_bytes=largest)
        self.assertEqual(report["published"], 1)
        self.assertEqual(report["over_size_limit"], 0)

    def test_outside_cases_are_published_only_on_request(self):
        public = self.public_repo()
        make_merge(
            public,
            {"a.rs": "head\nx\ntail\n"},
            {"a.rs": "head\no\ntail\n"},
            {"a.rs": "head\nt\ntail\n"},
            {"a.rs": "HEAD\no\ntail\n"},
            "inside",
        )
        self.build([public], self.gh())
        self.assertEqual(self.publish()["published"], 0)
        report = self.publish(max_outside=1)
        self.assertEqual(report["by_class"], {"outside": 1})
        (case_dir,) = self.published()
        case = json.loads((case_dir / "case.json").read_text())
        self.assertTrue(case["needs_outside_edits"])
        self.assertEqual(bc.leak_scan(self.root, self.local), [])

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
    def setUp(self):
        super().setUp()
        self.blobs = {}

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
            "needs_outside_edits": False,
            "source": {
                "repo": "me/r",
                "merge": "0" * 40,
                "parents": ["1" * 40, "2" * 40],
                "license": "MIT OR Apache-2.0",
            },
            "files": [
                {"path": "a.rs", "dir": "files/0", "language": "rust", "hunks": 1, "add_add": False}
            ],
        }
        case.update(overrides)
        return case

    def put_case(self, case, name="conflict-me-r-0123456789ab"):
        self.artifact("evals/cases/%s/case.json" % name, json.dumps(case))
        blobs = {"base": "a\nx\nz\n", "ours": "a\no\nz\n", "theirs": "a\nt\nz\n", "gold": "a\no\nz\n"}
        blobs.update(self.blobs)
        for version in bc.VERSIONS:
            self.artifact("evals/cases/%s/files/0/%s" % (name, version), blobs[version])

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

    def test_committed_case_integrity_is_recomputed(self):
        cases = {
            "hunk count": self.case(size={"files": 1, "hunks": 2}),
            "file hunks": self.case(files=[dict(self.case()["files"][0], hunks=2)]),
            "class": self.case(**{"class": "semantic"}),
            "outside flag": self.case(needs_outside_edits=True),
            "language": self.case(language="python", languages=["python"]),
            "path": self.case(files=[dict(self.case()["files"][0], path="../a.rs")]),
            "absolute path": self.case(files=[dict(self.case()["files"][0], path="/a.rs")]),
            "dir": self.case(files=[dict(self.case()["files"][0], dir="files/1")]),
            "licence expression": self.case(source=dict(self.case()["source"], license="MIT AND GPL-3.0")),
        }
        for label, case in cases.items():
            self.put_case(case)
            self.assertNotEqual(self.scan(), [], label)
        self.put_case(self.case())
        self.assertEqual(self.scan(), [])
        self.blobs = {"gold": "a\nsomething else\nz\n"}
        self.put_case(self.case())
        self.assertNotEqual(self.scan(), [])
        self.blobs = {"gold": "A\no\nz\n"}
        self.put_case(self.case(**{"class": "outside", "needs_outside_edits": True}))
        self.assertEqual(self.scan(), [])
        self.put_case(self.case(**{"class": "semantic"}))
        self.assertNotEqual(self.scan(), [])

    def test_case_directories_are_found_whatever_their_case(self):
        self.put_case(self.case(visibility="private"), name="Conflict-me-r-0123456789ab")
        self.assertNotEqual(self.scan(), [])

    def test_symlinks_are_findings(self):
        self.put_case(self.case())
        target = self.root / "evals/cases/conflict-me-r-0123456789ab/files/0"
        (target / "link").symlink_to(self.tmp)
        self.assertTrue(any("symlink" in f for f in self.scan()))
        (target / "link").unlink()
        (self.root / "evals/other").mkdir(parents=True)
        (self.root / "evals/other/link").symlink_to(self.tmp)
        self.assertTrue(any("symlink" in f for f in self.scan()))

    def test_more_secret_shapes(self):
        shapes = [
            "reach me at " + "someone" + "@" + "corp-internal.net",
            "host 93.184.216" + ".34 and 8.8" + ".4.4",
            "eyJhbGciOiJIUzI1NiJ9" + "." + "eyJzdWIiOiIxMjM0NTY3ODkwIn0" + "." + "abc123def456ghi789",
            "Authorization: Bearer " + "abcdefghijklmnopqrstuvwxyz0123456789",
            "AIza" + "SyA" + "0" * 32,
        ]
        for text in shapes:
            self.blobs = {"gold": "a\no\nz\n" + text + "\n"}
            self.put_case(self.case())
            self.assertTrue(any("pattern" in f for f in self.scan()), text)
        for allowed in ["a@example.com", "git@github.com:o/r.git", "127.0.0.1 and 10.0.0.1", "noreply@anthropic.com"]:
            self.blobs = {"gold": "a\no\nz\n" + allowed + "\n"}
            self.put_case(self.case())
            self.assertFalse(any("pattern" in f for f in self.scan()), allowed)

    def test_private_terms_are_caught_beyond_the_listed_targets(self):
        self.private_local()
        for target in ["evals/cases/happy-path-001/notes.txt", "evals/datasets/x.jsonl", "evals/freezes/y.txt"]:
            self.artifact(target, "zzhidden-proj\n")
            self.assertTrue(any("denylist" in f for f in self.scan()), target)
            (self.root / target).unlink()

    def test_gold_only_lines_are_private_terms(self):
        repo = make_repo(self.tmp / "code", "zzhidden-proj", "https://github.com/acme-zz/zzhidden-proj")
        gold_line = "let reconciled_confidential_balance = ledger.apply_hidden_adjustments();"
        simple_merge(repo, "a.rs", "c1", resolved="head\nours value_c1\n" + gold_line + "\ntail\n")
        bc.build([repo], self.local, FakeGh({"acme-zz/zzhidden-proj": {"private": "true"}}))
        self.artifact("docs/conflict-cases.md", gold_line + "\n")
        self.assertTrue(any("denylist" in f for f in self.scan()))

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

    def test_names_from_either_denylist_are_found_without_being_printed_or_rewritten(self):
        self.private_local()
        (self.local / "captures").mkdir()
        files = {
            "zzcaptured-proj": self.local / "captures" / "denylist.txt",
            "zzmanual-proj": self.local / "denylist.txt",
        }
        for name, path in files.items():
            path.write_text(name + "\n")
        before = {name: path.read_bytes() for name, path in files.items()}
        for name in files:
            self.artifact("docs/conflict-cases.md", "mentions %s here\n" % name)
            findings = self.scan()
            self.assertTrue(any("denylist" in f for f in findings), name)
            self.assertFalse(any(name in f for f in findings), name)
        self.artifact("docs/conflict-cases.md", "nothing here\n")
        self.assertEqual(self.scan(), [])
        self.assertEqual({n: p.read_bytes() for n, p in files.items()}, before)

    def test_generic_names_are_matched_when_qualified_by_any_owner(self):
        self.private_local()
        (self.local / "generic_names.txt").write_text("zzhidden-proj\n")
        for text in [
            "see other-owner/zzhidden-proj",
            "see Other_Owner/ZZHidden_Proj",
            "see acme.corp/zzhidden-proj.git",
            "a/zzhidden-proj",
        ]:
            self.artifact("docs/conflict-cases.md", text + "\n")
            self.assertTrue(any("denylist" in f for f in self.scan()), text)
        for text in [
            "the zzhidden-proj word",
            "other-owner/zzhidden-projx",
            "other-owner/xzzhidden-proj",
            "a zzhidden-proj/ directory",
        ]:
            self.artifact("docs/conflict-cases.md", text + "\n")
            self.assertEqual(self.scan(), [], text)

    def test_every_private_line_is_scanned_however_long_the_file(self):
        repo = make_repo(self.tmp / "code", "zzhidden-proj", "https://github.com/a/zzhidden-proj")
        lines = ["let confidential_value_number_%05d = compute_secret();" % i for i in range(1500)]
        body = "\n".join(lines) + "\n"
        make_merge(
            repo,
            {"a.rs": "head\n" + body},
            {"a.rs": "ours\n" + body},
            {"a.rs": "theirs\n" + body},
            {"a.rs": "ours\n" + body},
            "long",
        )
        bc.build([repo], self.local, FakeGh({"a/zzhidden-proj": {"private": "true"}}))
        for line in (lines[0], lines[-1]):
            self.artifact("docs/conflict-cases.md", line + "\n")
            self.assertTrue(any("content" in f for f in self.scan()), line)

    def test_truncated_private_terms_from_an_older_build_fail_the_scan(self):
        self.private_local()
        manifest = next((self.local / "private").glob("*/case.json"))
        case = json.loads(manifest.read_text())
        del case["terms"]["complete"]
        manifest.write_text(json.dumps(case))
        self.assertEqual(self.scan(), [])
        case["terms"]["lines"] = ["distinct private line %05d" % i for i in range(1000)]
        manifest.write_text(json.dumps(case))
        self.assertTrue(any("truncated" in f for f in self.scan()))
        case["terms"]["complete"] = True
        manifest.write_text(json.dumps(case))
        self.assertEqual(self.scan(), [])

    def test_the_scan_states_whether_a_denylist_was_used(self):
        def run(local):
            done = subprocess.run(
                [sys.executable, "-I", str(SCRIPT), "--local-dir", str(local),
                 "leak-scan", "--repo-root", str(self.root)],
                stdout=subprocess.PIPE,
            )
            return done.stdout.decode().strip()

        self.assertEqual(run(self.tmp / "absent"), "leak scan: 0 finding(s), without a local denylist")
        self.local.mkdir(mode=0o700)
        self.assertEqual(run(self.local), "leak scan: 0 finding(s), without a local denylist")
        (self.local / "denylist.txt").write_text("zzmanual-proj\n")
        self.assertEqual(run(self.local), "leak scan: 0 finding(s), with a local denylist")

    def test_committed_cases_with_marker_lines_in_a_source_are_findings(self):
        for version in ("base", "ours", "theirs"):
            self.blobs = {version: "a\n" + "<" * 9 + " nested\nz\n"}
            self.put_case(self.case())
            self.assertTrue(any("marker" in f for f in self.scan()), version)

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
