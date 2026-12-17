#!/bin/sh
# Scores the workspace: the score is the integer, and the loop goes again until it reaches 5.
v=$(cat value.txt)
if [ "$v" -lt 5 ]; then more=true; else more=false; fi
printf '{"score": %d, "more": %s}\n' "$v" "$more"
