<!-- search:begin -->
## Search (steps 10 to 12, measured by hand)

Not produced by the harness of step 1. Commands: `cargo run --release -p ibos-search --example search_perf -- 20000`
(also `--query-only DIR` for a new process) and `cargo run --release -p ibos-retrieval --example embed_perf -- prepare|sync|edit DIR`.
Zipf corpus, 60,000-word vocabulary, 5 passages per document, 4 cores, shared machine (run to run noise is 10 to 20%).

| Measure | Before | After |
|---|---|---|
| Indexing, 20,000 documents (100,000 passages) | 2,019 docs/s | 3,780 to 3,850 docs/s |
| Peak RSS while indexing | 20.6 MB | 18.4 MB |
| Unchanged rescan | 271 ms | 84 to 114 ms |
| One typo, 100,000 passages, p50 / p99 | 12.1 / 29.6 ms | 1.7 / 14.4 ms |
| One typo, 60,000 passages, p50 / p99 | not measured | 1.7 to 2.2 / 9.0 to 13.2 ms |
| First typo query in a new process, 100,000 / 60,000 passages | 161 ms / not measured | 20 ms / 11.6 ms |
| Repeated query (result cache) | same as the first | 0.003 ms |
| `Retriever` keyword with one typo, 3,000 documents, p50 | 8.9 ms | 1.3 ms |
| `Retriever` hybrid + fuzzy + rerank with one typo, p50 | 14.3 ms | 6.0 ms |
| Embedding 47,700 passages, peak RSS | 38.0 MB | 9.8 MB |
| Edit one paragraph, then sync vectors | re-embeds the document | 1 embedded, 4 copied |

Not kept: the integer dot product. It made the resident search 33% faster (14.0 to 9.4 ms for 60,000 x 384) but moved the dense
rows of the retrieval quality table by 0.001 to 0.003, and the design requires that table not to change.
<!-- search:end -->
