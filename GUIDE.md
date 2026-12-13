# appsearch-shim: keep your App Search apps running on plain Elasticsearch 9

Elastic removed Enterprise Search, including App Search, from Elastic 9.0. Enterprise Search 8.x
reaches End of Maintenance on **15 Jan 2027** and End of Support on **15 Jul 2027**
(elastic.co/support/eol). appsearch-shim is a single Rust binary that serves the App Search REST API
(`/api/as/v1/...`) on top of a plain Elasticsearch cluster. Your existing clients, such as
`@elastic/search-ui-app-search-connector`, `@elastic/app-search-javascript`, `@elastic/enterprise-search`
and `elastic-enterprise-search` (Python), keep working when you change only their base URL.

## Quick start

```sh
export APPSEARCH_PRIVATE_KEYS=private-yourkey   # comma-separated; the keys your apps already use
export APPSEARCH_SEARCH_KEYS=search-yourkey
docker compose up -d                              # Elasticsearch 9.4.1 + shim on :3002
```

To use an existing cluster, set `ELASTICSEARCH_URL`, plus `ELASTICSEARCH_API_KEY` or
`ELASTICSEARCH_USERNAME`/`ELASTICSEARCH_PASSWORD`.

## Supported API

| Area | Endpoints |
|---|---|
| Engines | list, create, get, delete; meta engines with add/remove source engines |
| Documents | index (POST, up to 100), partial update (PATCH), get by ids, list (paged), delete |
| Schema | get, update (text / number / date / geolocation); type changes need no reindex |
| Search | query, filters (all/any/none, values, number/date ranges, geo distance), value + range facets, sort, paging, `result_fields` raw + snippet, value/functional/proximity boosts, multi_search, meta-engine search with `engine|id` ids |
| Relevance | synonym sets (CRUD, applied at query time), curations (CRUD, promoted + hidden), search settings (field weights, result fields, boosts, precision) |
| Other | query_suggestion, click (accepted), analytics endpoints (empty) |
| Auth | private keys (full access), search keys (search, multi_search, query_suggestion, click only) |

Not implemented yet: crawler, adaptive relevance, API logs, credentials management API,
signed search keys (JWT), the `group` search parameter, and the v0 Elasticsearch passthrough.

## Verified against Elastic's own client tests

We ran the official `elastic/enterprise-search-python` App Search test suite (8.18.0) live against
the shim, with VCR recording off, after rebuilding the server state each cassette was recorded on:

- **6 of 9 pass unchanged:** list_engines, delete_documents, index_documents, not_authorized,
  meta_engine (create, add and remove source engines), create_signed_search_key. multi_search is
  marked xfail upstream.
- **3 compare exact values from Elastic's cloud demo engine** (relevance scores from a tuned engine,
  request ids, internal list order, suggestion ranking), so no reimplementation can reproduce them
  byte for byte. The shim returns the same structure and fields.
- **19 of 19 contract tests pass**, driven through the official client: synonyms, curations, schema,
  search settings, filters, facets, sort, snippets, search-key scope, meta-engine search, plus a
  structural replay of every recorded response (9 replays are skipped because a stateful official
  test already covers them).

- **Search UI:** the real `@elastic/search-ui-app-search-connector` 1.24.1, the connector Search UI
  apps ship, runs against the shim end to end: search with filters, disjunctive facets, snippets,
  autocomplete results and suggestions, and click logging (`compat/searchui`). The shim serves the
  `.json` endpoint suffixes and the CORS headers browser apps need.

Reproduce everything with `compat/run.sh`.

## Licensing

Community mode is free in production: up to 2 engines and 10,000 documents per engine (BSL 1.1,
converts to Apache-2.0 on 2030-12-13). Larger deployments need a license key in
`APPSEARCH_SHIM_LICENSE`, verified offline with Ed25519. The shim never phones home.
Buy one at https://appsearch.tensorust.com.

Elasticsearch is a trademark of elasticsearch B.V., registered in the U.S. and in other countries.
This project is not affiliated with or endorsed by Elastic.
