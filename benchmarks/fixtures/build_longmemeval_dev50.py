#!/usr/bin/env python3
"""Reproduce the pinned LongMemEval-S dev-50 fixture.

Inputs are the upstream 500-question `longmemeval_s_cleaned.json` and the
Python upstream's deterministic `lme_split_50_450.json`. The script writes the
dev IDs in split order as pretty UTF-8 JSON with LF newlines, then gzip-compresses
with `mtime=0` so archive bytes are reproducible on a stable Python/zlib build.
"""

import argparse
import gzip
import hashlib
import json
import urllib.request
from pathlib import Path

SPLIT_URL = "https://raw.githubusercontent.com/MemPalace/mempalace/8815db8/benchmarks/lme_split_50_450.json"
EXPECTED_LOGICAL_SHA256 = "1a3fe073301d541ca23ef76f7cd6791f03e44c0d10247ffa055a0daffdcc9bba"
EXPECTED_ARCHIVE_SHA256 = "3fc303c1748b6a2770420bbbfe52c9be283a32c8b37819fbcac04992ed95560b"


def load_split(source: str) -> list[str]:
    if source.startswith(("http://", "https://")):
        payload = urllib.request.urlopen(source, timeout=30).read().decode("utf-8")
    else:
        payload = Path(source).read_text(encoding="utf-8")
    split = json.loads(payload)
    dev = split.get("dev")
    if not isinstance(dev, list) or len(dev) != 50 or not all(isinstance(x, str) for x in dev):
        raise SystemExit("split file does not contain exactly 50 dev question ids")
    if split.get("seed") != 42 or split.get("dev_size") != 50:
        raise SystemExit("split file is not the expected seed=42 50/450 upstream split")
    return dev


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("dataset", help="path to full longmemeval_s_cleaned.json")
    parser.add_argument(
        "--split",
        default=SPLIT_URL,
        help="upstream split JSON path or URL (default: pinned upstream commit URL)",
    )
    parser.add_argument(
        "--output",
        default="benchmarks/fixtures/longmemeval_s_dev50.json.gz",
        help="gzip output path",
    )
    args = parser.parse_args()

    dev_ids = load_split(args.split)
    with open(args.dataset, encoding="utf-8") as handle:
        dataset = json.load(handle)
    by_id = {item.get("question_id"): item for item in dataset}
    missing = [question_id for question_id in dev_ids if question_id not in by_id]
    if missing:
        raise SystemExit(f"dataset is missing dev question ids: {missing}")
    selected = [by_id[question_id] for question_id in dev_ids]

    logical = (json.dumps(selected, ensure_ascii=False, indent=2) + "\n").encode("utf-8")
    logical_sha = hashlib.sha256(logical).hexdigest()
    output = Path(args.output)
    output.parent.mkdir(parents=True, exist_ok=True)
    with output.open("wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, compresslevel=9, mtime=0) as archive:
            archive.write(logical)
    archive_sha = hashlib.sha256(output.read_bytes()).hexdigest()

    print(f"questions={len(selected)}")
    print(f"sessions={sum(len(item['haystack_sessions']) for item in selected)}")
    print(f"logical_sha256={logical_sha}")
    print(f"archive_sha256={archive_sha}")
    if logical_sha != EXPECTED_LOGICAL_SHA256:
        raise SystemExit("logical fixture hash differs from the pinned repository hash")
    if archive_sha != EXPECTED_ARCHIVE_SHA256:
        raise SystemExit("archive hash differs from the pinned repository hash")


if __name__ == "__main__":
    main()
