#!/bin/sh
# The registered URL handler, run as `/bin/sh <dir>/deliver <url>`. It
# writes the URL as one line into the named pipe beside it, where the
# waiting session reads it. `${0%/*}` is this script's directory, so the
# script holds no path of its own.
printf '%s\n' "$1" > "${0%/*}/callback"
