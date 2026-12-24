"""Add OSR's optional include without replacing other services' configuration."""

import pathlib
import sys


def main() -> None:
    path = pathlib.Path(sys.argv[1])
    config = path.read_text()
    include = "    include /etc/nginx/snippets/osr*.conf;\n"
    if config.count(include) == 1:
        return
    anchor = "    include /etc/nginx/snippets/anki-sync.conf;\n"
    if config.count(anchor) != 1 or "snippets/osr" in config:
        raise SystemExit("Unexpected nginx site layout; inspect before adding OSR.")
    path.write_text(config.replace(anchor, anchor + include, 1))


if __name__ == "__main__":
    main()
