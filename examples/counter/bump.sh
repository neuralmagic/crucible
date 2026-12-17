#!/bin/sh
# Stands in for an agent turn: raise the integer in value.txt by one.
v=$(( $(cat value.txt) + 1 ))
echo "$v" > value.txt
printf '{"value": %d}\n' "$v"
