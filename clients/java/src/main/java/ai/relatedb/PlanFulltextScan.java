package ai.relatedb;

import com.fasterxml.jackson.annotation.JsonProperty;

/**
 * The fulltext scans one operator ran, by their work facts (ADR-0897): the
 * posting entries the scan read, the documents it scored, and its corpus
 * resolves served warm (a cache or memo hit) or built. Present on
 * {@link PlanActual#fulltextScan} and on a {@link PlanCombineSource}
 * of kind {@code fulltext}.
 */
public class PlanFulltextScan {
    @JsonProperty("postings_read")
    public long postingsRead;
    @JsonProperty("docs_scored")
    public long docsScored;
    @JsonProperty("corpus_warm")
    public long corpusWarm;
    @JsonProperty("corpus_built")
    public long corpusBuilt;
}
