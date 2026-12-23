# merge-scratch-limit

## Message

this merge's output of N bytes passes its limit

## SQLSTATE

53100

## Causes

A merge of segments writes its output under a scratch directory before it copies it into the index. Its scratch files and its output are counted as they grow, and a merge whose output would pass max_merged_segment_size (or whose scratch would pass its limit) stops there: its files are removed and nothing is published.

## Diagnose

Compare the number in the message with the index's max_merged_segment_size.

## Fix

Nothing is needed: the segments stay as they are, and VACUUM merges within the cap. To merge into larger segments, raise the index's max_merged_segment_size.

## Example

```
ERROR:  this merge's output of 70254592 bytes passes its limit
HINT:  The segments stay unmerged; raise the index's max_merged_segment_size to merge them into larger segments.  See bitbm25 error merge-scratch-limit.
```
