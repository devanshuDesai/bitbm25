# facet-type-unsupported

## Message

winnow.facet does not count values of type T

## SQLSTATE

0A000

## Causes

`winnow.facet` counts values of the kinds a facet is exact for: `text` and `varchar` (keywords,
identified and ordered by their bytes whatever the collation), `smallint`, `integer`, `bigint`,
`boolean`, `date`, `timestamp`, `timestamptz` and `uuid`, domains over them, and arrays of them
(each distinct non-NULL element once per row). Floats and `numeric` (equal values with different
texts: `-0` and `0`, `1.0` and `1.00`), ranges, `jsonb` and other types are refused.

## Diagnose

The message names the input's type.

## Fix

Facet over a column of one of those types, or over an expression that makes one, e.g.
`winnow.facet(round(price)::bigint)` or `winnow.facet(width_bucket(price, 0, 100, 10))`. For
counts by value of any type, `GROUP BY` it with `count(*)`.

## Example

```
ERROR:  winnow.facet does not count values of type double precision
HINT:  winnow.facet counts keyword, integer, bool, date, timestamp, timestamptz and uuid values and arrays of them.  See winnow error facet-type-unsupported.
```
