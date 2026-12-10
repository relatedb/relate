//! `Aggregating` function rows: the aggregate catalogue, including the
//! snake_case aliases and the GQL `stddev_*` spellings — each alias row
//! derived from the row it aliases, so the two cannot drift.

use super::{FunctionCategory, FunctionMeta};
use crate::catalog_meta::ProcArgMeta;

const COLLECT: FunctionMeta = FunctionMeta::described(
    "collect",
    FunctionCategory::Aggregating,
    "Returns a list containing the values returned by an expression.",
    &[ProcArgMeta::described(
        "input",
        "A value aggregated into a list.",
        "ANY",
    )],
    "LIST<ANY>",
);

const PERCENTILE_CONT: FunctionMeta = FunctionMeta::described(
    "percentileCont",
    FunctionCategory::Aggregating,
    "Returns the percentile of a value over a group using linear interpolation.",
    &[
        ProcArgMeta::described("input", "A value to be aggregated.", "FLOAT"),
        ProcArgMeta::described("percentile", "A percentile between 0.0 and 1.0.", "FLOAT"),
    ],
    "FLOAT",
);

const PERCENTILE_DISC: FunctionMeta = FunctionMeta::described(
    "percentileDisc",
    FunctionCategory::Aggregating,
    "Returns the nearest `INTEGER` or `FLOAT` value to the given percentile over a group using a rounding method.",
    &[
        ProcArgMeta::described("input", "A value to be aggregated.", "INTEGER | FLOAT"),
        ProcArgMeta::described("percentile", "A percentile between 0.0 and 1.0.", "FLOAT"),
    ],
    "INTEGER | FLOAT",
);

const ST_DEV: FunctionMeta = FunctionMeta::described(
    "stDev",
    FunctionCategory::Aggregating,
    "Returns the standard deviation for the given value over a group for a sample of a population.",
    &[ProcArgMeta::described(
        "input",
        "The value to calculate the standard deviation of.",
        "FLOAT",
    )],
    "FLOAT",
);

const ST_DEV_P: FunctionMeta = FunctionMeta::described(
    "stDevP",
    FunctionCategory::Aggregating,
    "Returns the standard deviation for the given value over a group for an entire population.",
    &[ProcArgMeta::described(
        "input",
        "The value to calculate the population standard deviation of.",
        "FLOAT",
    )],
    "FLOAT",
);

pub(super) const ENTRIES: &[FunctionMeta] = &[
    FunctionMeta::described(
        "avg",
        FunctionCategory::Aggregating,
        "Returns the average of a set of `INTEGER`, `FLOAT` or `DURATION` values.",
        &[ProcArgMeta::described(
            "input",
            "A value aggregated to form an average.",
            "INTEGER | FLOAT | DURATION",
        )],
        "INTEGER | FLOAT | DURATION",
    ),
    COLLECT,
    COLLECT.renamed("collect_list"),
    FunctionMeta::described(
        "count",
        FunctionCategory::Aggregating,
        "Returns the number of values or rows.",
        &[ProcArgMeta::described(
            "input",
            "A value to be aggregated.",
            "ANY",
        )],
        "INTEGER",
    ),
    FunctionMeta::described(
        "max",
        FunctionCategory::Aggregating,
        "Returns the maximum value in a set of values.",
        &[ProcArgMeta::described(
            "input",
            "A value to be aggregated.",
            "ANY",
        )],
        "ANY",
    ),
    FunctionMeta::described(
        "min",
        FunctionCategory::Aggregating,
        "Returns the minimum value in a set of values.",
        &[ProcArgMeta::described(
            "input",
            "A value to be aggregated.",
            "ANY",
        )],
        "ANY",
    ),
    PERCENTILE_CONT,
    PERCENTILE_CONT.renamed("percentile_cont"),
    PERCENTILE_DISC,
    PERCENTILE_DISC.renamed("percentile_disc"),
    ST_DEV,
    ST_DEV.renamed("stdev_samp"),
    ST_DEV.renamed("stddev_samp"),
    ST_DEV_P,
    ST_DEV_P.renamed("stdev_pop"),
    ST_DEV_P.renamed("stddev_pop"),
    FunctionMeta::described(
        "sum",
        FunctionCategory::Aggregating,
        "Returns the sum of a set of `INTEGER`, `FLOAT` or `DURATION` values",
        &[ProcArgMeta::described(
            "input",
            "A value to be aggregated.",
            "INTEGER | FLOAT | DURATION",
        )],
        "INTEGER | FLOAT | DURATION",
    ),
];
