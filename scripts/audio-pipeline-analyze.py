#!/usr/bin/env python3
"""Offline, read-only analyzer for GPT Wrapper diagnostic float32 WAVs.

Usage: python3 scripts/audio-pipeline-analyze.py PATH/TO/audio-UUID
Uses only the Python standard library; never opens an audio device or network.
"""
import argparse
import array
import json
import math
from statistics import median
from pathlib import Path
import struct
import sys

MAX_WAV_BYTES = 16_000_056


def read_wav(path):
    if path.stat().st_size > MAX_WAV_BYTES:
        raise ValueError("WAV exceeds diagnostic sample limit")
    data = path.read_bytes()
    if len(data) < 12 or data[:4] != b"RIFF" or data[8:12] != b"WAVE":
        raise ValueError("not a RIFF/WAVE file")
    if struct.unpack_from("<I", data, 4)[0] + 8 != len(data):
        raise ValueError("truncated or inconsistent RIFF size")
    fmt = None
    pcm = None
    fact = None
    offset = 12
    while offset + 8 <= len(data):
        tag, size = struct.unpack_from("<4sI", data, offset)
        offset += 8
        if offset + size > len(data):
            raise ValueError("truncated chunk")
        chunk = data[offset:offset + size]
        if tag == b"fmt ":
            if len(chunk) < 16:
                raise ValueError("truncated fmt")
            fmt = struct.unpack_from("<HHIIHH", chunk)
        elif tag == b"data":
            pcm = chunk
        elif tag == b"fact":
            if size < 4:
                raise ValueError("truncated fact")
            fact = struct.unpack_from("<I", chunk)[0]
        offset += size + size % 2
    if fmt is None or pcm is None:
        raise ValueError("missing fmt/data")
    code, channels, rate, byte_rate, align, bits = fmt
    if code != 3 or bits != 32 or channels < 1 or rate < 1:
        raise ValueError("expected native-normalized IEEE float32 diagnostics")
    if align != channels * 4 or byte_rate != rate * align or len(pcm) % align:
        raise ValueError("invalid frame alignment")
    frames = len(pcm) // align
    if fact is not None and fact != frames:
        raise ValueError("fact frame count mismatch")
    samples = array.array("f")
    samples.frombytes(pcm)
    if sys.byteorder != "little":
        samples.byteswap()
    return samples, rate, channels


def analyze(samples, rate, channels):
    peak = squares = 0.0
    clipped = zeros = zero_runs = jumps = nonfinite = 0
    previous = [None] * channels
    for i, value in enumerate(samples):
        channel = i % channels
        last = previous[channel]
        if not math.isfinite(value):
            nonfinite += 1
            previous[channel] = None
            continue
        peak = max(peak, abs(value))
        squares += value * value
        clipped += abs(value) >= 0.999
        zeros += value == 0
        zero_runs += value == 0 and last != 0
        jumps += last is not None and abs(value - last) > 0.5
        previous[channel] = value
    return dict(samples=len(samples), frames=len(samples) // channels,
                durationSeconds=len(samples) / channels / rate,
                peak=peak, rms=math.sqrt(squares / max(1, len(samples) - nonfinite)),
                clippedSamples=clipped, zeroSamples=zeros,
                zeroRunsPerChannel=zero_runs, adjacentJumpsOver0_5=jumps,
                nonfiniteSamples=nonfinite,
                zeroSecondsChannelAverage=zeros / channels / rate)


def analyze_session(folder):
    manifest = json.loads((folder / "manifest.json").read_text())
    if manifest.get("schemaVersion") != 1:
        raise ValueError("unsupported manifest schema")
    result = dict(schemaVersion=1, termination=manifest["termination"], stages={},
                  segmentCounters=manifest["segmentCounters"],
                  sourceSequence=manifest["A"]["sequence"],
                  limitations=manifest["limitations"])
    for key, filename in [("A", "A_decoded.wav"), ("B", "B_rendered.wav"),
                          ("C", "C_blackhole_capture.wav")]:
        path = folder / filename
        if not path.exists():
            result["stages"][key] = dict(status="unavailable", manifest=manifest[key])
            continue
        samples, rate, channels = read_wav(path)
        metrics = analyze(samples, rate, channels)
        result["stages"][key] = dict(sampleRate=rate, channels=channels,
                                     complete=manifest[key]["complete"], analysis=metrics)
    output = manifest["B"]
    if "streamGeneration" in output:
        result["outputStreamGeneration"] = output["streamGeneration"]
    if "nativeStop" in manifest["C"]["capture"]:
        result["inputNativeStop"] = manifest["C"]["capture"]["nativeStop"]
    if "analysis" in result["stages"]["B"]:
        stage = result["stages"]["B"]
        seconds = (manifest["pttEndUs"] - manifest["pttStartUs"]) / 1_000_000
        gaps = [
            right["timeUs"] - left["timeUs"]
            for left, right in zip(output["blocks"], output["blocks"][1:])
        ]
        stage["pttSeconds"] = seconds
        stage["samplesPerPttWindow"] = (
            stage["analysis"]["samples"] / (seconds * stage["sampleRate"] * stage["channels"])
            if seconds > 0 else None
        )
        stage["callbackGapUsMedian"] = median(gaps) if gaps else None
        stage["callbackGapsUnder2ms"] = sum(gap < 2000 for gap in gaps)
    return result


def analyze_lifecycle(path):
    opened = []
    stopped = []
    pending = None
    conflicts = []
    failures = []
    snapshots = []
    rechecks = []
    with path.open() as log:
        for line in log:
            _, marker, payload = line.partition("[gptw-audio] ")
            if not marker or not payload.lstrip().startswith("{"):
                continue
            record = json.loads(payload)
            name, data = record["event"], record["data"]
            gen = data.get("generation")
            if gen is not None and name == "bridgeStreamOpenAttempt":
                if pending is not None:
                    conflicts.append(dict(previousGeneration=pending, openAttempt=gen))
                pending = gen
            elif gen is not None and name == "bridgeStreamOpened":
                opened.append(data)
            elif gen is not None and name == "bridgeStreamStopped":
                stopped.append(data)
                if gen == pending and data.get("stopResult") == "paused_and_disposed":
                    pending = None
            elif name == "bridgeStreamOpenFailed":
                failures.append(data)
                # A failed build never acquired an owner. A failed start still
                # requires the corresponding successful native retirement.
                if gen is not None and gen == pending and data.get("reason") == "output_open_failed":
                    pending = None
            elif name == "bridgeStreamRetireFailed":
                failures.append(data)
            elif name == "bridgeStreamMetrics":
                snapshots.append(data)
            elif name == "bridgeRecheck":
                rechecks.append(data)
    return dict(opened=opened, stopped=stopped, lastGenerationAwaitingStop=pending,
                orderingConflicts=conflicts, failures=failures, metrics=snapshots, rechecks=rechecks)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--operator-log", type=Path)
    args = parser.parse_args()
    try:
        result = analyze_session(args.folder)
        if args.operator_log is not None:
            result["outputLifecycle"] = analyze_lifecycle(args.operator_log)
        print(json.dumps(result, indent=2, allow_nan=False))
    except (OSError, ValueError, KeyError, struct.error) as error:
        parser.exit(1, f"Audio diagnostic analysis failed: {error}\n")


if __name__ == "__main__":
    main()
