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
parser.add_argument("--request-timeout", type=int, default=12, metavar="SECONDS",
                    help="peer timeout for re-requesting an outstanding block")
parser.add_argument("--audio-ahead-pieces", type=int, metavar="COUNT",
                    help="override the 512 MiB forward audio window, or disable it with zero")
options = parser.parse_args()
if options.request_timeout < 1 or (options.audio_ahead_pieces is not None and options.audio_ahead_pieces < 0):
    parser.error("Expected a positive block timeout and a nonnegative audio window")
work = options.work.resolve()
report = options.status.resolve()
metainfo = lt.torrent_info(str(options.metainfo))
audio_ahead = options.audio_ahead_pieces
if audio_ahead is None:
    audio_ahead = ((512 << 20) + metainfo.piece_length() - 1) // metainfo.piece_length()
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
selected = [i for i, priority in enumerate(priorities) if priority]
selected_bytes = sum(fs.file_size(i) for i in selected)
params.file_priorities = priorities
# A checkpoint also stores independent piece priorities. Rebuild those from
# this run's file policy, retaining the verified pieces in the resume data.
piece_priorities = [0] * metainfo.num_pieces()
for i, priority in enumerate(priorities):
    size = fs.file_size(i)
    if not priority or not size:
        continue
    offset = fs.file_offset(i)
    for piece in range(offset // metainfo.piece_length(), (offset + size - 1) // metainfo.piece_length() + 1):
        piece_priorities[piece] = max(piece_priorities[piece], priority)
params.piece_priorities = piece_priorities
settings = {
    'listen_interfaces': '0.0.0.0:0',
    'enable_upnp': False, 'enable_natpmp': False, 'enable_lsd': False,
    'enable_incoming_tcp': False, 'enable_incoming_utp': False,
    'unchoke_slots_limit': 0, 'allowed_fast_set_size': 0,
    'connections_limit': 100, 'download_rate_limit': 48 * 1024**2,
    'request_timeout': options.request_timeout,
    # Manual read, resume and flush replies are always posted. Excluding
    # storage notifications keeps the automatic finish flush out of this queue.
    'alert_mask': int(lt.alert.category_t.error_notification |
                      lt.alert.category_t.status_notification | lt.alert.category_t.piece_progress_notification),
    'aio_threads': 3, 'enable_dht': not metainfo.priv(),
    'apply_ip_filter_to_trackers': True,
}
session = lt.session(settings)
request_timeout = session.get_settings()['request_timeout']
filter_ = lt.ip_filter()
for cidr in ('0.0.0.0/8', '10.0.0.0/8','100.64.0.0/10','127.0.0.0/8',
             '169.254.0.0/16','172.16.0.0/12','192.168.0.0/16','224.0.0.0/4',
             '240.0.0.0/4','::1/128','fc00::/7','fe80::/10'):
    net = ipaddress.ip_network(cidr)
    filter_.add_rule(str(net.network_address), str(net.broadcast_address), 1)
session.set_ip_filter(filter_)
handle = session.add_torrent(params)
handle.set_max_uploads(0)
reader = PieceServer(handle, metainfo, report, PurePosixPath(metainfo.name(), 'Game'), audio_ahead, piece_priorities)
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

checkpoint_pending = False
checkpoint_again = False
checkpoint_data = None

def request_checkpoint():
    global checkpoint_pending, checkpoint_again
    if checkpoint_pending:
        checkpoint_again = True
    else:
        checkpoint_pending = True
        handle.save_resume_data()

def alerts():
    global checkpoint_pending, checkpoint_again, checkpoint_data
    for alert in session.pop_alerts():
        reader.accept(alert)
        if isinstance(alert, lt.save_resume_data_alert):
            # Snapshot first. Pieces may finish concurrently with a flush.
            checkpoint_data = lt.write_resume_data_buf(alert.params)
            handle.flush_cache()
        elif isinstance(alert, lt.cache_flushed_alert) and checkpoint_data is not None:
            atomic(resume, checkpoint_data)
            checkpoint_data = None
            checkpoint_pending = False
        elif isinstance(alert, (lt.save_resume_data_failed_alert, lt.file_error_alert, lt.torrent_error_alert)):
            raise RuntimeError(alert.message())
    if checkpoint_again and not checkpoint_pending:
        checkpoint_again = False
        request_checkpoint()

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
    # Piece granularity counts only bytes from completed pieces inside each file.
    # The torrent status can also count partial pieces and adjoining excluded files.
    progress = handle.file_progress(1)
    verified = sum(progress[i] for i in selected)
    finished = [names[i] for i in selected if progress[i] == fs.file_size(i)]
    complete = len(finished) == len(selected)
    stats = dict(state=str(status.state), wanted=selected_bytes, verified=verified,
                 received=status.total_payload_download, uploaded=status.total_payload_upload,
                 bytes_per_sec=status.download_payload_rate, peers=status.num_peers, seeds=status.num_seeds,
                 trackers=len(params.trackers), complete=complete, finished=finished, timestamp=int(time.time()),
                 request_timeout_seconds=request_timeout, audio_ahead_pieces=audio_ahead, audio_window=reader.window_status(),
                 bvh_window=reader.window_status(bvh=True),
                 failed_bytes=status.total_failed_bytes, redundant_bytes=status.total_redundant_bytes,
                 waiting_pieces=reader.update_progress(verified))
    stats["files"] = {names[i]: {"verified": progress[i], "size": fs.file_size(i), "priority": priorities[i]}
                      for i in selected}
    atomic(report/'progress.json', json.dumps(stats, indent=2).encode())
    if status.errc.value():
        raise RuntimeError(status.errc.message())
    if complete and not transfer_paused:
        handle.pause()
        request_checkpoint()
        transfer_paused = True
    if not complete and shutil.disk_usage(work).free < 32 * 1024**3:
        raise OSError('Insufficient free space on the dedicated server')
    if not transfer_paused and time.monotonic() >= next_checkpoint:
        request_checkpoint()
        next_checkpoint = time.monotonic() + 45
reader.close()
handle.pause()
request_checkpoint()
checkpoint_deadline = time.monotonic() + 18
while checkpoint_pending and time.monotonic() < checkpoint_deadline:
    session.wait_for_alert(300)
    alerts()
if checkpoint_pending:
    raise RuntimeError('Timed out waiting for the final storage checkpoint')
print('Selected files verified' if complete else 'Transfer paused', flush=True)
