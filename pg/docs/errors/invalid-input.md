# invalid-input

## Message

varies (the engine's message)

## SQLSTATE

22023

## Causes

A value given to the engine is outside what it accepts, outside query text (for example engine_tuning).

## Diagnose

The message names the value; the DETAIL lists the facts.

## Fix

Use a valid value; for engine_tuning the valid knobs are in the message.

## Example

```
ERROR:  unknown tuning "nope=1": the knobs are order=length and order=added
HINT:  Check the value the message names.  See bitbm25 error invalid-input.
```
