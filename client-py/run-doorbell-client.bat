@echo off
rem Starts the doorbell client without console window (e.g. for autostart).
cd /d "%~dp0"
start "" .venv\Scripts\pythonw.exe -m doorbell_client
