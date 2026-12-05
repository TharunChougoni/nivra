#!/usr/bin/env python3
"""Load, verify, activate or drop a research_history release.

    load_release.py load   RELEASE_DIR -- PSQL...
    load_release.py verify RELEASE_DIR -- PSQL...
    load_release.py drop   RELEASE_DIR -- PSQL...

PSQL is a command that runs psql on the target, such as
`psql postgresql://user@host/db` or `docker exec -i CONTAINER psql -U postgres -d DB`.
Create the schema once first with `research_history_schema.sql`.
`load` is safe to repeat. A release that is already complete is left alone, and
a half-loaded one is removed and loaded again. It becomes active only after its
contents match the files. Nivra reads only complete releases, through
`nivra_store::market_archive::research_history`. Needs Python 3.14 and psql,
and nothing else.
"""
import hashlib, json, pathlib, re, subprocess, sys
from compression import zstd

IDENT = re.compile(r"[a-z_]+( DESC)?")
# The dataset names readers accept (`ReleaseRef::validate`).
NAME = re.compile(r"[a-z0-9_]{1,64}")
# Small tables carry keys the big ones use, and cascade when the release goes.
HYPER = ("daily_bars", "option_minute_bars", "index_minute_bars")


def main(action, directory, psql):
    directory = pathlib.Path(directory)
    raw = (directory / "manifest.json").read_bytes()
    manifest, sha = json.loads(raw), hashlib.sha256(raw).hexdigest()
    if not NAME.fullmatch(manifest["name"]) or manifest.get("unit") not in ("day", "minute"):
        raise SystemExit("release_manifest_invalid")
    for f in manifest["files"]:
        if "table" in f:
            assert all(IDENT.fullmatch(x) for x in [f["table"], *f["columns"], *f["order"], *f.get("range", [])[:1]]), f

    def sql(text, **kw):
        r = subprocess.run([*psql, "-X", "-q", "-At", "-v", "ON_ERROR_STOP=1", "-f", "-"], input=("SET search_path = research_history, public; SET statement_timeout = 0;\n" + text).encode(), capture_output=True, **kw)
        if r.returncode:
            raise SystemExit("psql_failed " + r.stderr.decode()[:800])
        return r.stdout.decode().strip()

    def release():
        row = sql(f"SELECT release_id, complete FROM releases WHERE manifest_sha256 = '{sha}'")
        return (int(row.split("|")[0]), row.endswith("|t")) if row else (None, False)

    def drop(rid):
        sql(f"BEGIN; DELETE FROM active_releases WHERE release_id = {rid}; UPDATE releases SET complete = false WHERE release_id = {rid}; COMMIT;")
        for table in HYPER:
            sql(f"DELETE FROM {table} WHERE release_id = {rid}")
        sql(f"DELETE FROM releases WHERE release_id = {rid}")

    def verify(rid):
        # One digest per table, over the rows in file order.
        for table, parts in groups(manifest):
            want, rows = hashlib.sha256(), 0
            for f in parts:
                with zstd.open(directory / f["file"], "rb") as body:
                    body.readline()
                    for line in body:
                        want.update(line)
                        rows += 1
            got, seen = hashlib.sha256(), 0
            f = parts[0]
            bounds = " AND {0} >= {1} AND {0} < {2}".format(f["range"][0], *map(int, f["range"][1:])) if "range" in f else ""
            query = f"SET search_path = research_history, public; SET statement_timeout = 0; COPY (SELECT {', '.join(f['columns'])} FROM {table} WHERE release_id = {rid}{bounds} ORDER BY {', '.join(f['order'])}) TO STDOUT (FORMAT csv)"
            p = subprocess.Popen([*psql, "-X", "-q", "-v", "ON_ERROR_STOP=1", "-c", query], stdout=subprocess.PIPE)
            for line in p.stdout:
                got.update(line)
                seen += 1
            if p.wait() or seen != rows or got.digest() != want.digest():
                raise SystemExit(f"release_contents_differ {table} rows {seen} of {rows}")
            print("verified", f["file"], rows, flush=True)
        for table, parts in tables(manifest).items():
            n = int(sql(f"SELECT count(*) FROM {table} WHERE release_id = {rid}"))
            if n != sum(f["rows"] for f in parts):
                raise SystemExit(f"release_row_count {table} {n}")

    rid, complete = release()
    if action == "drop":
        if rid:
            drop(rid)
        return print("dropped", rid)
    if action == "verify":
        if not complete:
            raise SystemExit("release_not_loaded")
        return verify(rid)
    for f in manifest["files"]:
        if hashlib.sha256((directory / f["file"]).read_bytes()).hexdigest() != f["sha256"]:
            raise SystemExit(f"release_file_checksum {f['file']}")
    if complete:
        return print("already loaded", rid)
    if rid:
        drop(rid)
    text = raw.decode().replace("'", "''")
    rid = int(sql(f"INSERT INTO releases (name, manifest_sha256, manifest) VALUES ('{manifest['name']}', '{sha}', '{text}') RETURNING release_id"))
    prefix = f"{rid},".encode()
    for f in manifest["files"]:
        if "table" not in f:
            continue
        copy = f"SET search_path = research_history, public; SET statement_timeout = 0; COPY {f['table']} (release_id, {', '.join(f['columns'])}) FROM STDIN (FORMAT csv)"
        p = subprocess.Popen([*psql, "-X", "-q", "-v", "ON_ERROR_STOP=1", "-c", copy], stdin=subprocess.PIPE)
        with zstd.open(directory / f["file"], "rb") as body:
            body.readline()
            for line in body:
                p.stdin.write(prefix + line)
        p.stdin.close()
        if p.wait():
            raise SystemExit(f"release_load_failed {f['file']}")
        if f["table"] in HYPER:
            sql(f"SELECT count(compress_chunk(c, if_not_compressed => true)) FROM show_chunks('{f['table']}') c")
        print("loaded", f["file"], f["rows"], flush=True)
    for table in tables(manifest):
        sql(f"ANALYZE {table}")
    verify(rid)
    sql(f"BEGIN; UPDATE releases SET complete = true WHERE release_id = {rid}; INSERT INTO active_releases VALUES ('{manifest['name']}', {rid}) ON CONFLICT (name) DO UPDATE SET release_id = {rid}; COMMIT")
    print("active", manifest["name"], rid, sha)


def groups(manifest):
    """Files that are checked together: a ranged file alone, the rest by table."""
    for table, parts in tables(manifest).items():
        yield from ((table, [f]) for f in parts) if "range" in parts[0] else [(table, parts)]


def tables(manifest):
    out = {}
    for f in manifest["files"]:
        if "table" in f:
            out.setdefault(f["table"], []).append(f)
    return out


if __name__ == "__main__":
    if len(sys.argv) < 5 or sys.argv[1] not in ("load", "verify", "drop") or sys.argv[3] != "--":
        raise SystemExit(__doc__)
    main(sys.argv[1], sys.argv[2], sys.argv[4:])
