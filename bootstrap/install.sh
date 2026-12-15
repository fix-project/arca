#!/bin/sh
set -eu

fix="$RUNFILES_DIR/$1"
seed="$RUNFILES_DIR/$2"
shift 2
exec "$fix" bootstrap "$seed" "$@"
