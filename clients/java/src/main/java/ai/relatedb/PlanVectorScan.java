package ai.relatedb;

import com.fasterxml.jackson.annotation.JsonProperty;

/**
 * The vector scans one operator ran, by the path that served each (ADR-0705,
 * ADR-0424): the packed matrix, the binary companion's prune and exact rerank,
 * or the value sweep they decline to. Present on
 * {@link PlanActual#vectorScan} only when a vector scan ran on the operator.
 */
public class PlanVectorScan {
    public long matrix;
    @JsonProperty("value_scan")
    public long valueScan;
    public long companion;
}
