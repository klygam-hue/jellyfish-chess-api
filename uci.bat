@echo off
cd /d "%~dp0"
"%~dp0rust-api\target\release\jellyfish-api.exe" uci
