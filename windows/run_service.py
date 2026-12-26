"""Mantiene RecordNet en marcha en Windows (lo ejecuta la tarea programada "RecordNet").

Espera a que la VPN asigne la IP, arranca el servidor y lo reinicia si se detiene.
"""
from pathlib import Path
import os
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parent.parent
BIND = os.environ.get('RECORDNET_BIND', '10.8.0.3')
LOG = ROOT / '.local' / 'service.log'

def main():
    LOG.parent.mkdir(exist_ok=True)
    while True:
        with LOG.open('a', encoding='utf-8') as log:
            log.write(f'{time.strftime("%Y-%m-%d %H:%M:%S")} Iniciando RecordNet en {BIND}\n')
            log.flush()
            code = subprocess.call([sys.executable, str(ROOT / 'server.py'), '--bind', BIND], cwd=ROOT, stdout=log, stderr=log)
            log.write(f'{time.strftime("%Y-%m-%d %H:%M:%S")} RecordNet se detuvo (código {code}). Reinicio en 15 s.\n')
        time.sleep(15)

if __name__ == '__main__':
    main()
