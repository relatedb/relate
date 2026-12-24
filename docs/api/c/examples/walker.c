/*
 * The typed value walker (ADR-0502 §1): a complete recursive decoder over
 * every kind. Handles are owned by the result (no per-value free);
 * out-of-kind access is a defined refusal that never poisons the handle.
 *
 *   cc -I surfaces/relate-ffi/include example.c -L target/debug -lrelate_ffi
 */
#include <inttypes.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include "relate.h"

void print_value(relate_value v);

static void print_bytes(const char *s, size_t len) {
    putchar('"');
    for (size_t i = 0; i < len; i++) {
        if (s[i] == '\0') fputs("\\u0000", stdout); else putchar(s[i]);
    }
    putchar('"');
}

static int64_t comp(relate_status (*get)(relate_value, int64_t *), relate_value v) {
    int64_t out = 0;
    get(v, &out); /* in-kind by construction: the caller switched on the kind */
    return out;
}

static void print_wall_clock(relate_value v) {
    printf("%02" PRId64 ":%02" PRId64 ":%02" PRId64 ".%09" PRId64,
           comp(relate_value_hour, v), comp(relate_value_minute, v),
           comp(relate_value_second, v), comp(relate_value_nanosecond, v));
}

static void print_date(relate_value v) {
    printf("%04" PRId64 "-%02" PRId64 "-%02" PRId64, comp(relate_value_year, v),
           comp(relate_value_month, v), comp(relate_value_day, v));
}

static void print_offset_and_zone(relate_value v) {
    printf("%+" PRId64 "s", comp(relate_value_offset_seconds, v));
    const char *zone = relate_value_zone(v); /* "" when offset-only */
    if (zone != NULL && zone[0] != '\0') printf("[%s]", zone);
}

static void print_list(relate_value v) {
    long long n = relate_value_list_len(v);
    putchar('[');
    for (long long i = 0; i < n; i++) {
        if (i) fputs(", ", stdout);
        print_value(relate_value_list_get(v, i)); /* child: result-owned */
    }
    putchar(']');
}

static void print_map(relate_value v) {
    long long n = relate_value_map_len(v);
    putchar('{');
    for (long long i = 0; i < n; i++) {
        size_t len = 0;
        const char *key = relate_value_map_key(v, i, &len);
        if (i) fputs(", ", stdout);
        print_bytes(key, len);
        fputs(": ", stdout);
        print_value(relate_value_map_get(v, key));
    }
    putchar('}');
}

static int is_int_dtype(const char *dtype) {
    static const char *const ints[] = {"INTEGER8", "INTEGER16", "INTEGER32", "INTEGER"};
    for (size_t i = 0; i < sizeof ints / sizeof ints[0]; i++) {
        if (strcmp(dtype, ints[i]) == 0) return 1;
    }
    return 0;
}

void print_value(relate_value v) {
    int kind = relate_value_kind(v);
    switch (kind) {
    case -1:
        fputs("<no value>", stdout); /* a NULL handle, not Cypher null */
        return;
    case RELATE_V_NULL:
        fputs("null", stdout);
        return;
    case RELATE_V_BOOL: {
        uint8_t b = 0;
        relate_value_bool(v, &b);
        fputs(b ? "true" : "false", stdout);
        return;
    }
    case RELATE_V_INT:
        printf("%" PRId64, comp(relate_value_int, v));
        return;
    case RELATE_V_FLOAT: {
        double d = 0.0;
        relate_value_float(v, &d); /* NaN and +-Inf arrive as themselves */
        printf("%.17g", d);
        return;
    }
    case RELATE_V_UUID: /* ADR-0747: string accessor serves canonical lowercase text */
    case RELATE_V_STRING: {
        size_t len = 0;
        const char *s = relate_value_string(v, &len);
        print_bytes(s, len);
        return;
    }
    case RELATE_V_NODE:
        printf("(%s #%" PRId64 " ", relate_value_element_id(v),
               comp(relate_value_id, v)); /* the deprecated numeric id */
        print_list(v); /* labels */
        putchar(' ');
        print_map(v); /* properties */
        putchar(')');
        return;
    case RELATE_V_RELATIONSHIP:
        printf("[%s #%" PRId64 ":%s %s #%" PRId64 "->%s #%" PRId64 " ",
               relate_value_element_id(v), comp(relate_value_id, v),
               relate_value_string(v, NULL), /* the type */
               relate_value_start_element_id(v), comp(relate_value_start_id, v),
               relate_value_end_element_id(v), comp(relate_value_end_id, v));
        print_map(v);
        putchar(']');
        return;
    case RELATE_V_PATH: /* node, rel, node, ... */
    case RELATE_V_LIST:
        print_list(v);
        return;
    case RELATE_V_MAP:
        print_map(v);
        return;
    case RELATE_V_POINT: {
        int32_t srid = 0, dim = 0;
        double x = 0, y = 0, z = 0;
        relate_value_point(v, &srid, &dim, &x, &y, &z);
        printf("point(srid=%d, %g, %g", srid, x, y);
        if (dim == 3) printf(", %g", z);
        putchar(')');
        return;
    }
    case RELATE_V_DATE:
        print_date(v);
        return;
    case RELATE_V_TIME:
        print_wall_clock(v);
        print_offset_and_zone(v);
        return;
    case RELATE_V_LOCAL_TIME:
        print_wall_clock(v);
        return;
    case RELATE_V_DATETIME:
        print_date(v);
        putchar('T');
        print_wall_clock(v);
        print_offset_and_zone(v);
        return;
    case RELATE_V_LOCAL_DATETIME:
        print_date(v);
        putchar('T');
        print_wall_clock(v);
        return;
    case RELATE_V_DURATION: {
        int64_t months = 0, days = 0, seconds = 0, nanos = 0;
        relate_value_duration(v, &months, &days, &seconds, &nanos);
        printf("duration(months=%" PRId64 ", days=%" PRId64 ", seconds=%" PRId64
               ", nanos=%" PRId64 ")", months, days, seconds, nanos);
        return;
    }
    case RELATE_V_VECTOR: {
        const char *dtype = relate_value_vector_dtype(v);
        long long dim = relate_value_vector_dim(v);
        printf("vector<%s>[", dtype);
        for (long long i = 0; i < dim; i++) {
            if (i) fputs(", ", stdout);
            if (is_int_dtype(dtype)) {
                int64_t n = 0;
                relate_value_vector_int(v, i, &n);
                printf("%" PRId64, n);
            } else {
                double d = 0.0;
                relate_value_vector_float(v, i, &d);
                printf("%g", d);
            }
        }
        putchar(']');
        return;
    }
    default:
        printf("<unsupported value kind %d>", kind); /* a later, additive ABI */
        return;
    }
}

static void report_error(const char *what, const char *detail) {
    fprintf(stderr, "%s failed: %s\n", what, detail);
}

static void take_error(const char *what, char *err) {
    report_error(what, err);
    relate_free_string(err);
}

static int require(int ok, const char *fmt, ...) {
    if (!ok) {
        fputs("expected ", stderr);
        va_list ap;
        va_start(ap, fmt);
        vfprintf(stderr, fmt, ap);
        va_end(ap);
        fputc('\n', stderr);
    }
    return ok;
}

/* Run one statement, refusing both failure modes through report_error:
 * a transport-level RELATE_ERROR status and an error result. */
static relate_query_result run(relate_connection conn, const char *cypher) {
    relate_query_result out = NULL;
    char *err = NULL;
    if (relate_query_params(conn, cypher, NULL, &out, &err) != RELATE_OK) {
        take_error("query_params", err);
        return NULL;
    }
    if (relate_result_is_error(out)) {
        report_error("statement", relate_result_error_json(out));
        relate_destroy_result(out);
        return NULL;
    }
    return out;
}

/* The example's result has one row; look a named cell up in that row. */
static int first_row_cell(relate_query_result r, const char *name, relate_value *out) {
    if (!require(relate_row_count(r) == 1, "one row, got %lld", relate_row_count(r))) return 0;
    long long n = relate_column_count(r);
    for (long long i = 0; i < n; i++) {
        if (strcmp(relate_column_name(r, i), name) == 0) {
            *out = relate_value_at(r, 0, i);
            return 1;
        }
    }
    return require(0, "no column %s in the result", name);
}

static int refuses_int(relate_status (*get)(relate_value, int64_t *), relate_value v,
                       const char *what) {
    int64_t out = 42;
    return require(get(v, &out) == RELATE_ERROR && out == 42, "%s", what);
}

static int serves_bytes(relate_value v, const char *want, size_t wanted, const char *what) {
    size_t len = 0;
    const char *s = relate_value_string(v, &len);
    return require(s != NULL && len == wanted && memcmp(s, want, wanted) == 0, "%s", what);
}

/* Cypher null is a handle of kind NULL -- never a NULL handle. */
static int verify_null(relate_value v) {
    return require(relate_value_kind(v) == RELATE_V_NULL, "kind NULL for the null cell");
}

/* Out-of-kind access is a defined refusal: the status is the report,
 * the out-param is untouched, and the handle stays usable. */
static int verify_refusals(relate_value v) {
    return refuses_int(relate_value_int, v, "value_int to refuse a STRING") &&
           refuses_int(relate_value_id, v, "value_id to refuse a STRING");
}

/* A STRING with an interior NUL crosses whole through value_string. */
static int verify_interior_nul(relate_value v) {
    return serves_bytes(v, "a\0b", 3, "the interior-NUL string to cross whole");
}

/* A UUID (ADR-0747) has its own walker kind; value_string serves its
 * canonical lowercase hyphenated text. */
static int verify_uuid(relate_value v) {
    return require(relate_value_kind(v) == RELATE_V_UUID, "kind UUID for the uuid() cell") &&
           serves_bytes(v, "550e8400-e29b-41d4-a716-446655440000", 36, "the canonical UUID text");
}

/* Numeric entity ids (ADR-0506): the INTEGER id() returns. */
static int verify_entity_id(relate_value v) {
    int64_t eid = -1;
    return require(relate_value_id(v, &eid) == RELATE_OK && eid == 0,
                   "value_id to read the first node's id");
}

static int verify_row(relate_query_result r) {
    relate_value nothing = NULL, nul = NULL, id = NULL, a = NULL;
    return first_row_cell(r, "nothing", &nothing) && first_row_cell(r, "nul", &nul) &&
           first_row_cell(r, "id", &id) && first_row_cell(r, "a", &a) &&
           verify_null(nothing) && verify_refusals(nul) && verify_interior_nul(nul) &&
           verify_uuid(id) && verify_entity_id(a);
}

int main(void) {
    relate_database db = NULL;
    relate_connection conn = NULL;
    relate_query_result r = NULL;
    char *err = NULL;

    if (relate_database_open(":memory:", &db, &err) != RELATE_OK) {
        take_error("database_open", err);
        return 1;
    }
    if (relate_connect_namespace(db, NULL, &conn, &err) != RELATE_OK) {
        take_error("connect_namespace", err);
        return 1;
    }
    /* One row over most of the kinds: scalars with an interior NUL and a
     * beyond-2^53 int, an entity pair, containers, temporals, a point, a
     * vector, a UUID and a null cell. */
    r = run(conn,
            "CREATE (a:Person {name: 'Ada'})-[k:KNOWS {since: 1833}]->"
            "(b:Person {name: 'Charles'}) "
            "RETURN 1 AS one, 9007199254740993 AS big, 'a\\u0000b' AS nul, a, k, "
            "[x IN [1.5, null] | x] AS xs, "
            "{m: duration('P1Y2M'), t: time('09:30+01:00')} AS m, "
            "datetime({year: 2026, month: 11, day: 4, timezone: 'Europe/Berlin'}) AS dt, "
            "point({x: 1, y: 2, z: 3}) AS p, vector([1, 2, 3], 3, INTEGER8) AS v, "
            "null AS nothing, uuid('550e8400-e29b-41d4-a716-446655440000') AS id");
    if (!r) return 1;
    for (long long col = 0; col < relate_column_count(r); col++) {
        printf("%s = ", relate_column_name(r, col));
        print_value(relate_value_at(r, 0, col));
        putchar('\n');
    }

    int ok = verify_row(r);
    relate_destroy_result(r);
    relate_disconnect(conn);
    relate_database_close(db);
    return ok ? 0 : 1;
}
