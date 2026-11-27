import argparse
import ipaddress
import json
import os
from pathlib import Path, PurePosixPath
import signal
import shutil
import time
from urllib.parse import urlsplit
import libtorrent as lt

from piece_server import PieceServer

parser = argparse.ArgumentParser(description="Receive the selected game files and serve verified ranges")
parser.add_argument("--work", type=Path, default=Path("/work"))
parser.add_argument("--status", type=Path, default=Path("/status"))
parser.add_argument("--metainfo", type=Path, default=Path("/kit/package.torrent"))
options = parser.parse_args()
work = options.work.resolve()
report = options.status.resolve()
metainfo = lt.torrent_info(str(options.metainfo))
fs = metainfo.files()
params = lt.add_torrent_params()
resume = report / 'resume.bin'
if resume.is_file():
    params = lt.read_resume_data(resume.read_bytes())
    if params.info_hashes != metainfo.info_hashes():
        raise ValueError('Resume data belongs to another package')
params.ti = metainfo
params.save_path = str(work)
params.storage_mode = lt.storage_mode_t.storage_mode_sparse
params.flags &= ~(lt.torrent_flags.paused | lt.torrent_flags.auto_managed)
params.flags |= lt.torrent_flags.override_trackers | lt.torrent_flags.override_web_seeds
params.trackers = [a.url for a in metainfo.trackers() if urlsplit(a.url).hostname not in ('retracker.local', 'localhost')]
params.http_seeds = []
params.url_seeds = []
params.max_uploads = 0
names = []
priorities = []
for idx in range(fs.num_files()):
    path = PurePosixPath(fs.file_path(idx))
    if path.is_absolute() or '..' in path.parts or (fs.file_flags(idx) & lt.file_storage.flag_symlink):
        raise ValueError('Unexpected path in package')
    names.append(str(path))
    if path.parts[:2] != (metainfo.name(), 'Game'):
        priorities.append(0)
    elif path.suffix.lower() in ('.exe', '.dll', '.config', '.bin', '.pri', '.xml') or path.name == 'shaders.rpf':
        priorities.append(7)
    elif path.name == "audio.rpf":
        priorities.append(6)
    else:
        priorities.append(4)
if not any(priorities):
    raise ValueError('The Game directory is missing')
params.file_priorities = priorities
settings = {
    'listen_interfaces': '0.0.0.0:0',
    'enable_upnp': False, 'enable_natpmp': False, 'enable_lsd': False,
    'enable_incoming_tcp': False, 'enable_incoming_utp': False,
    'unchoke_slots_limit': 0, 'allowed_fast_set_size': 0,
    'connections_limit': 100, 'download_rate_limit': 48 * 1024**2,
    'alert_mask': int(lt.alert.category_t.error_notification | lt.alert.category_t.storage_notification | lt.alert.category_t.status_notification),
    'aio_threads': 3, 'enable_dht': not metainfo.priv(),
    'apply_ip_filter_to_trackers': True,
}
session = lt.session(settings)
filter_ = lt.ip_filter()
for cidr in ('0.0.0.0/8', '10.0.0.0/8','100.64.0.0/10','127.0.0.0/8',
             '169.254.0.0/16','172.16.0.0/12','192.168.0.0/16','224.0.0.0/4',
             '240.0.0.0/4','::1/128','fc00::/7','fe80::/10'):
    net = ipaddress.ip_network(cidr)
    filter_.add_rule(str(net.network_address), str(net.broadcast_address), 1)
session.set_ip_filter(filter_)
handle = session.add_torrent(params)
handle.set_max_uploads(0)
reader = PieceServer(handle, metainfo, report, PurePosixPath(metainfo.name(), 'Game'))
stopping = False
def stop(signum, frame):
    global stopping
    stopping = True
signal.signal(signal.SIGTERM, stop)
signal.signal(signal.SIGINT, stop)

def atomic(path, data):
    tmp = path.with_suffix('.tmp')
    tmp.write_bytes(data)
    os.replace(tmp, path)

def alerts():
    for alert in session.pop_alerts():
        reader.accept(alert)
        if isinstance(alert, lt.save_resume_data_alert):
            atomic(resume, lt.write_resume_data_buf(alert.params))
        if isinstance(alert, (lt.file_error_alert, lt.torrent_error_alert)):
            raise RuntimeError(alert.message())

next_checkpoint = time.monotonic() + 30
complete = False
transfer_paused = False
next_progress = 0
while not stopping:
    alerts()
    if time.monotonic() < next_progress:
        session.wait_for_alert(200)
        continue
    next_progress = time.monotonic() + 4
    status = handle.status()
    if not transfer_paused and status.state == lt.torrent_status.downloading:
        reader.prefetch_heads()
    progress = handle.file_progress(1)
    finished = [name for i,name in enumerate(names) if priorities[i] and progress[i] == fs.file_size(i)]
    complete = len(finished) == sum(x > 0 for x in priorities)
    stats = dict(state=str(status.state), wanted=status.total_wanted, verified=status.total_wanted_done,
                 received=status.total_payload_download, uploaded=status.total_payload_upload,
                 bytes_per_sec=status.download_payload_rate, peers=status.num_peers, seeds=status.num_seeds,
                 trackers=len(params.trackers), complete=complete, finished=finished, timestamp=int(time.time()))
    stats["files"] = {name: {"verified": progress[i], "size": fs.file_size(i), "priority": priorities[i]}
                      for i, name in enumerate(names) if priorities[i]}
    atomic(report/'progress.json', json.dumps(stats, indent=2).encode())
    if status.errc.value():
        raise RuntimeError(status.errc.message())
    if complete and not transfer_paused:
        handle.pause()
        handle.save_resume_data()
        transfer_paused = True
    if not complete and shutil.disk_usage(work).free < 32 * 1024**3:
        raise OSError('Insufficient free space on the dedicated server')
    if time.monotonic() >= next_checkpoint:
        handle.save_resume_data()
        next_checkpoint = time.monotonic() + 45
reader.close()
handle.pause()
handle.save_resume_data()
for _ in range(60):
    if session.wait_for_alert(300):
        for alert in session.pop_alerts():
            if isinstance(alert, lt.save_resume_data_alert):
                atomic(resume, lt.write_resume_data_buf(alert.params))
                print('Selected files verified' if complete else 'Transfer paused', flush=True)
                raise SystemExit(0)
