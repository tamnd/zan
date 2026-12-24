#!/usr/bin/env bash
# Which build files of the packages does Lake need, and which ones Lean?
# Usage: need.sh PROJECT TOOLCHAIN_DIR
set -u
P=$1 T=$2
cat > "$P/Probe.lean" <<'L'
import Mathlib
example (a b : ℝ) (h : a ≤ b) : a - b ≤ 0 := by linarith
example : Nat.Prime 97 := by norm_num
#check riemannZeta
L
export PATH="$T/bin:$PATH"
probe() { # NAME
    ( cd "$P" || exit
      /usr/bin/time -f '%e s %M KB' -o /tmp/t timeout 900 lake build --no-build Mathlib > /tmp/o 2>&1; echo "RESULT $1: lake build --no-build Mathlib: exit $? $(tail -1 /tmp/t) $(grep -c 'would\|target' /tmp/o)"
      tail -3 /tmp/o | cut -c1-200
      /usr/bin/time -f '%e s %M KB' -o /tmp/t lake env lean Probe.lean > /tmp/o 2>&1; echo "RESULT $1: lake env lean: exit $? $(tail -1 /tmp/t)"
      tail -3 /tmp/o | cut -c1-200 )
}
probe all
probe all-again
for class in .c .hash .ilean .olean.server .olean.private .ir .ltar .git .lean .trace; do
    # Move the class away and put it back after the probe. The names stay.
    rm -rf "$P/away" && mkdir "$P/away"
    if [ "$class" = .git ]; then
        (cd "$P/.lake/packages" && find . -maxdepth 2 -name .git -print0 | tar --null -T - -cf "$P/away/a.tar" && find . -maxdepth 2 -name .git -exec rm -rf {} +)
    else
        # `.ir` must not take `.ir.sig`, `.olean` is a different class.
        (cd "$P/.lake/packages" && find . -name .git -prune -o -type f -name "*$class" -print0 > "$P/away/l"
         tar --null -T "$P/away/l" -cf "$P/away/a.tar" && xargs -0 rm -f < "$P/away/l")
    fi
    probe "without $class"
    tar -C "$P/.lake/packages" -xpf "$P/away/a.tar"
done
rm -rf "$P/away"
probe all-back
