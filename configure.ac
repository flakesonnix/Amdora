AC_PREREQ([2.71])
AC_INIT([amdora],[0.5.0],[https://github.com/flakesonnix/Amdora/issues])
AM_INIT_AUTOMAKE([foreign -Wall -Werror subdir-objects])
AC_PROG_CC
AC_PATH_PROG([CARGO],[cargo])
if test -z "$CARGO"; then AC_MSG_ERROR([cargo not found - install Rust via rustup: https://rustup.rs]); fi
SDK=$(xcrun --sdk macosx --show-sdk-path 2>/dev/null)
AC_SUBST([SDK])
AC_CONFIG_FILES([Makefile])
AC_OUTPUT
