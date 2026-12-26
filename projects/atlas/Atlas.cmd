@echo off
setlocal
cd /d "%~dp0"
set "ATLAS_PYTHON=python"
if exist "build\env\Scripts\python.exe" set "ATLAS_PYTHON=build\env\Scripts\python.exe"
if exist "runtime\python.exe" set "ATLAS_PYTHON=runtime\python.exe"
"%ATLAS_PYTHON%" -u atlas.py serve --open --report reports\wikimedia.json --report reports\holdout.json --report reports\later.json --report reports\cold.json %*
if errorlevel 1 pause
