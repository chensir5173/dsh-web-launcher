@echo off
rem fake-dsh.cmd - Windows wrapper for fake-dsh.mjs (arguments and env vars are forwarded unchanged).
rem See fake-dsh.mjs header for supported CLI flags and FAKE_DSH_* environment variables.
node "%~dp0fake-dsh.mjs" %*
