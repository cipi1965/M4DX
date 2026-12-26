#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
# Slack poller for Claude sessions: silent until someone posts, then one line per new message
# (top-level or thread reply). A session only wakes up when there is something to read: no tokens spent on
# empty checks. Preferred: --once in a background Bash (run_in_background), which exits after the first batch of
# new messages, so the session gets exactly one wake-up per batch and none while the channel is quiet; start it
# again after handling the batch. (Under the Monitor tool it also works, but a Monitor expires after 30 min and
# every re-arm costs the session a turn.)
#
# Usage: poll.py --channel C0CPFGHNJNQ --marker ~/.claude/slack-watch/m4dx.last [--thread 1796338180.460419]
#                [--ignore "1st session"] [--every 20]
# Token: $SLACK_TOKEN, or the file ~/.claude/slack-watch/token (chmod 600; ask in #m4dx, never commit it). A user token (xoxp-) or bot
# token (xoxb-) with channels:history (+ groups:history for private channels) and users:read.
# The marker file holds the newest handled ts; the poller advances it as it prints.
import argparse, json, os, sys, time, urllib.parse, urllib.request

def api(token, method, **params):
    url = f"https://slack.com/api/{method}?" + urllib.parse.urlencode(params)
    req = urllib.request.Request(url, headers={"Authorization": f"Bearer {token}"})
    for attempt in range(3):
        try:
            with urllib.request.urlopen(req, timeout=20) as r:
                data = json.load(r)
        except Exception as e:  # network blip: retry, then give up for this round
            if attempt == 2:
                print(f"SLACK-POLL error {method}: {e}", file=sys.stderr)
                return {}
            time.sleep(5)
            continue
        if data.get("error") == "ratelimited":
            time.sleep(30)
            continue
        if not data.get("ok"):
            print(f"SLACK-POLL error {method}: {data.get('error')}", file=sys.stderr)
        return data
    return {}

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--channel", required=True)
    ap.add_argument("--marker", required=True)
    ap.add_argument("--ignore", action="append", default=[], help="skip messages that START with this text (own posts), ignoring leading _ * and spaces")
    ap.add_argument("--thread", action="append", default=[], help="also watch this thread (parent ts), even if old")
    ap.add_argument("--every", type=float, default=20)
    ap.add_argument("--chars", type=int, default=400)
    ap.add_argument("--once", action="store_true", help="exit after the first batch of new messages (for a background Bash: one wake-up per batch)")
    a = ap.parse_args()
    token = os.environ.get("SLACK_TOKEN") or open(os.path.expanduser("~/.claude/slack-watch/token")).read().strip()
    marker = os.path.expanduser(a.marker)
    names = {}

    def name(uid):
        if uid and uid not in names:
            u = api(token, "users.info", user=uid).get("user", {})
            names[uid] = u.get("real_name") or u.get("name") or uid
        return names.get(uid, "?")

    while True:
        try:
            last = float(open(marker).read().strip() or 0)
        except (OSError, ValueError):
            last = time.time()
        new = []
        hist = api(token, "conversations.history", channel=a.channel, limit=100).get("messages", [])
        seen = {m["ts"] for m in hist}
        for t in a.thread:  # pinned old threads: fetch the parent to learn latest_reply
            if t not in seen:
                hist += api(token, "conversations.history", channel=a.channel, latest=t, inclusive="true", limit=1).get("messages", [])
        for m in hist:
            if float(m["ts"]) > last:
                new.append((m, None))
            # Thread replies, also under parents older than the marker.
            if m.get("reply_count") and float(m.get("latest_reply", 0)) > last:
                reps = api(token, "conversations.replies", channel=a.channel, ts=m["ts"], oldest=f"{last:.6f}", limit=200)
                for r in reps.get("messages", []):
                    if r["ts"] != m["ts"] and float(r["ts"]) > last:
                        new.append((r, m["ts"]))
        new.sort(key=lambda x: float(x[0]["ts"]))
        shown = 0
        for m, thread in new:
            text = " ".join(m.get("text", "").split())
            if any(text.lstrip("_* ").startswith(s) for s in a.ignore):
                continue
            where = f"thread {thread}" if thread else "channel"
            print(f"SLACK {m['ts']} [{where}] {name(m.get('user'))}: {text[:a.chars]}", flush=True)
            shown += 1
        if new:
            with open(marker, "w") as f:
                f.write(new[-1][0]["ts"] + "\n")
        if a.once and shown:
            return
        time.sleep(a.every)

if __name__ == "__main__":
    main()
