// Drive the real @elastic/search-ui-app-search-connector (what Search UI apps ship) against the shim.
const assert = require("assert");
const Connector = require("@elastic/search-ui-app-search-connector").default;
const c = new Connector({ searchKey: "search-testkey123", engineName: "national-parks-demo", endpointBase: process.env.SHIM_URL || "http://127.0.0.1:3002" });
(async () => {
  const state = { searchTerm: "canyon", current: 1, resultsPerPage: 5, filters: [{ field: "states", values: ["Utah"], type: "all" }], sortField: "", sortDirection: "" };
  const cfg = { facets: { states: { type: "value", size: 5 }, world_heritage_site: { type: "value" } },
                result_fields: { title: { raw: {}, snippet: { size: 100, fallback: true } }, states: { raw: {} } }, disjunctiveFacets: ["states"] };
  const r = await c.onSearch(state, cfg);
  assert(r.totalResults > 0, "results");
  assert(r.results.every(x => x.states.raw.includes("Utah")), "filter applied");
  assert(r.results[0].title.raw.includes("Canyon"), "top hit is a canyon: " + r.results[0].title.raw);
  assert(r.facets.states[0].data.length > 1, "disjunctive facet ignores own filter");
  assert(r.requestId, "requestId");
  const a = await c.onAutocomplete({ searchTerm: "yel" }, { results: { resultsPerPage: 3, result_fields: { title: { raw: {} } } }, suggestions: { types: { documents: { fields: ["title"] } }, size: 4 } });
  assert(a.autocompletedResults[0].title.raw === "Yellowstone", "autocomplete results");
  assert(a.autocompletedSuggestions.documents[0].suggestion === "yellowstone", "suggestions");
  await c.onResultClick({ query: "canyon", documentId: r.results[0].id.raw, requestId: r.requestId, tags: [] });
  console.log("search-ui connector OK:", r.totalResults, "results;", r.results.map(x => x.title.raw).join(", "),
              "| facet states:", JSON.stringify(r.facets.states[0].data.slice(0, 3)));
})().catch(e => { console.error("FAIL", e.message || e); process.exit(1); });
