- `hermit replay --autopilot` replays a recording whose standard output went to
  a file when its own output is a pipe, a socket or a terminal. It stopped with
  exit 125 and "Illegal seek".
  - Such an output gets the bytes in the order the guest wrote them. Where the
    guest went back and wrote over part of its file, the replayed stream holds
    both writes, and only a replay into a file looks like the recorded file.
