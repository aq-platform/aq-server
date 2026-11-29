#!/bin/sh
# The shared worker recipe is staged in the private session home.
exec /bin/sh "$AQ_SUPERVISOR_IDLE_SCRIPT" "$@"
