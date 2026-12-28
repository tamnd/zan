#!/usr/bin/env python3
"""A small stand-in for the REPL of leanprover-community.

An environment is the list of the commands that made it, and the answer to
`#show` has that list. So a test sees on which commands a command ran.
"""
import json
import os
import sys
import tempfile
import time

envs, proofs = [], []


def run(request):
    if "tactic" in request:
        number = request["proofState"]
        if number >= len(proofs):
            return {"message": "Unknown proof state."}
        proofs.append(proofs[number] + [request["tactic"]])
        return {"proofState": len(proofs) - 1, "goals": proofs[-1]}
    env = request.get("env")
    if env is not None and env >= len(envs):
        return {"message": "Unknown environment."}
    if "pickleTo" in request:
        return {"env": env}
    text = request["cmd"]
    before = [] if env is None else envs[env]
    if "import Missing" in text:
        return {"message": "unknown module prefix 'Missing'"}
    answer, messages = {}, []
    if "import Odd" in text:
        messages.append({"severity": "warning", "data": "odd: " + repr(text)})
    for word in text.split():
        if word.startswith("SLEEP"):
            time.sleep(float(word[5:]))
        elif word == "CRASH":
            sys.exit("the stand-in crashed")
        elif word == "GROW":
            file = os.path.join(tempfile.gettempdir(), f"zan-pool-{os.getpid()}")
            with open(file, "w") as f:
                f.write("1000000")
            time.sleep(20)
        elif word == "ROOM":
            # Too much for a process that already has other imports.
            if len(envs) > 1:
                return run({"cmd": "GROW"})
        elif word == "#show":
            messages.append({"severity": "info", "data": "|".join(before)})
        elif word == "#pid":
            messages.append({"severity": "info", "data": str(os.getpid())})
        elif word == "sorry":
            proofs.append([text.strip()])
            answer.setdefault("sorries", []).append({"proofState": len(proofs) - 1})
    envs.append(before + [text.strip()])
    answer["env"] = len(envs) - 1
    if messages:
        answer["messages"] = messages
    return answer


text = ""
for line in sys.stdin:
    if line.strip():
        text += line
        continue
    if text:
        print(json.dumps(run(json.loads(text)), indent=1) + "\n", flush=True)
    text = ""
