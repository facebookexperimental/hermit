- `hermit run` starts a program that `--bind` or `--mount` puts in place as a
  single file, such as `hermit run --bind=$PWD/prog:/tmp/prog:ro -- /tmp/prog`.
  It stopped before the guest started, with exit 127 and "Not a directory".
  Binding the directory that holds the program already worked.
