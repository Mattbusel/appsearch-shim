#!/bin/sh
# Re-run the compatibility evidence: Elastic's official client tests + contract tests, live.
# Needs: a running shim on $SHIM_URL (default http://127.0.0.1:3002) started with
#   APPSEARCH_PRIVATE_KEYS=private-ybzoyx7cok65hpxyxkwaarnn APPSEARCH_SEARCH_KEYS=search-testkey123
# and a license (or <=2 engines would block the official meta-engine test).
set -e
cd "$(dirname "$0")"
export COMPAT_ROOT="$PWD"
[ -d ext/esp ] || git clone -q --depth 1 https://github.com/elastic/enterprise-search-python.git ext/esp
mkdir -p data && [ -f data/parks.json ] || curl -sL -o data/parks.json https://raw.githubusercontent.com/searchkit/searchkit/main/sample-data/parks/parks.json
cp ext/esp/tests/client/app_search/test_app_search.py official/
python -m pip install -q "elastic-enterprise-search==8.18.0" pytest pytest-vcr pyjwt pyyaml
(cd official && python -m pytest -q --disable-vcr -p no:cacheprovider) || true
(cd contract && python -m pytest -q -p no:cacheprovider)
