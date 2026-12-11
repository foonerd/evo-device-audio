#!/usr/bin/env python3
"""Regenerate tests/data/tone_lr_alac.frames and tests/data/tone_lr_alac.pcm.sha256.

375 Apple Lossless packets of 352 frames each: a continuous 440 Hz tone on the
left and 880 Hz on the right, 44.1 kHz, 16-bit, stereo. Each 352-frame chunk of
the tone is encoded on its own with ffmpeg, so every packet is one self-
contained ALAC frame (ffmpeg's encoder makes 4096-frame packets otherwise). The
frames file is a sequence of [u32 big-endian length][packet]. The sha256 file
holds the hash of the source PCM (interleaved s16le), which decoding the frames
must reproduce exactly: Apple Lossless is lossless.

    make_alac_frames.py tone_lr_alac.frames tone_lr_alac.pcm.sha256
"""
import hashlib, os, struct, subprocess, sys, tempfile

out_frames, out_sha = sys.argv[1], sys.argv[2]
PACKETS, FRAMES = 375, 352


def mdat(data):
    """The payload of the 'mdat' box of a one-packet MP4 file: that packet."""
    pos = 0
    while pos + 8 <= len(data):
        size, kind = struct.unpack('>I4s', data[pos:pos + 8])
        header = 8
        if size == 1:
            size, header = struct.unpack('>Q', data[pos + 8:pos + 16])[0], 16
        if kind == b'mdat':
            return data[pos + header:pos + size]
        pos += size
    raise SystemExit('no mdat box')


pcm = subprocess.run(
    ['ffmpeg', '-hide_banner', '-loglevel', 'error',
     '-f', 'lavfi', '-i', 'sine=frequency=440:duration=3',
     '-f', 'lavfi', '-i', 'sine=frequency=880:duration=3',
     '-filter_complex', 'amerge=inputs=2', '-ar', '44100', '-f', 's16le', '-'],
    capture_output=True, check=True).stdout
pcm = pcm[:PACKETS * FRAMES * 4]
assert len(pcm) == PACKETS * FRAMES * 4
frames = b''
with tempfile.TemporaryDirectory() as tmp:
    for i in range(PACKETS):
        chunk = pcm[i * FRAMES * 4:(i + 1) * FRAMES * 4]
        path = os.path.join(tmp, 'chunk.m4a')
        subprocess.run(
            ['ffmpeg', '-hide_banner', '-loglevel', 'error', '-y',
             '-f', 's16le', '-ar', '44100', '-ac', '2', '-i', 'pipe:',
             '-c:a', 'alac', '-f', 'ipod', path],
            input=chunk, check=True)
        packet = mdat(open(path, 'rb').read())
        frames += struct.pack('>I', len(packet)) + packet
open(out_frames, 'wb').write(frames)
open(out_sha, 'w').write(hashlib.sha256(pcm).hexdigest() + '\n')
