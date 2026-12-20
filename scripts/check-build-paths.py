import sys
from pathlib import Path


def main():
    if len(sys.argv) < 2:
        raise SystemExit("usage: check-build-paths.py <binary> [binary ...]")
    prefixes = {str(path) for path in (Path.home(), Path.cwd()) if path != path.parent}
    prefixes |= {prefix.replace("\\", "/") for prefix in prefixes}
    encoded = {
        prefix.lower().encode(encoding)
        for prefix in prefixes
        for encoding in ("utf-8", "utf-16-le")
    }
    for filename in sys.argv[1:]:
        path = Path(filename)
        data = path.read_bytes().lower()
        if any(prefix in data for prefix in encoded):
            raise SystemExit(f"local build path embedded in {path.name}")


if __name__ == "__main__":
    main()
