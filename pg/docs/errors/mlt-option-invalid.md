# mlt-option-invalid

## Message

more_like_this's <option> is <value> (or: min_doc_frequency is above max_doc_frequency)

## SQLSTATE

22023

## Causes

A `bitbm25.more_like_this` count is negative (`min_term_frequency`, `min_doc_frequency`, `max_doc_frequency`, `max_query_terms`, `min_word_length`, `max_word_length`), `min_doc_frequency` is above `max_doc_frequency`, `min_word_length` above `max_word_length`, or `boost_factor` is outside 0 to 10000 (TINQL's boost range), infinite or NaN. In the jsonb form, the document is not an object, a value is not a string, or `field` or `path` is given (the document's keys name the fields).

## Diagnose

The DETAIL gives the values.

## Fix

Pass counts of 0 or more with each minimum at most its maximum; NULL leaves a maximum out, and `boost_factor => NULL` writes no boosts. Pass the jsonb form `{"field": "text", ..}` without `field` or `path`.

## Example

```
ERROR:  more_like_this's min_doc_frequency is above max_doc_frequency
DETAIL:  min_doc_frequency is 5, max_doc_frequency 2.
HINT:  Pass the values the detail allows.  See bitbm25 error mlt-option-invalid.
```
