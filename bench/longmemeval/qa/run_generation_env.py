# SPDX-License-Identifier: Elastic-2.0
"""Run LongMemEval's `run_generation.py` without exposing the API key.

The original script takes the key as `--openai_key` (visible to other users
in `ps`) and prints all of its arguments, key included, into the run log.
This wrapper loads the script as a module, parses its arguments with a
placeholder key, logs them with the key redacted, and only then puts the real
key from `OPENAI_API_KEY` into the parsed arguments. The script itself is not
modified.

    python run_generation_env.py /path/to/run_generation.py [its arguments, without --openai_key]
"""

import importlib.util
import os
import sys

PLACEHOLDER = "from-env"


def main():
    script, rest = sys.argv[1], sys.argv[2:]
    if "--openai_key" in rest:
        sys.exit("pass the key in OPENAI_API_KEY, not --openai_key")
    spec = importlib.util.spec_from_file_location("lme_run_generation", script)
    gen = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(gen)  # defines functions; its __main__ block does not run

    sys.argv = [script, *rest, "--openai_key", PLACEHOLDER]
    args = gen.parse_args()
    gen.check_args(args)  # prints the arguments: only the placeholder is logged
    # A placeholder also works behind a proxy that injects the real key.
    args.openai_key = os.environ.get("OPENAI_API_KEY") or "proxy-injected"
    gen.main(args)


if __name__ == "__main__":
    main()
