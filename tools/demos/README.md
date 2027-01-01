# Demos and pictures

Everything here can be made again after the interface changes.

| Script | Makes |
|---|---|
| `record.py` | `docs/public/*.cast`, by running the real `tether` against simulated boards |
| `render.py` | `assets/*_demo.gif` from those casts; `--mp4 DIR` for videos |
| `figures.mjs` | `assets/*.png` from `figures.html` |

```sh
cargo build --release --workspace
sudo python3 tools/demos/record.py --nuttx ../nuttx/nuttx    # all scenes, or name one
pip install pyte pillow
python3 tools/demos/render.py docs/public/*.cast
node tools/demos/figures.mjs
```

Recording needs Linux with `tmux`, `socat` and `busybox`, and root to create
`/dev/ttyUSB0`. It refuses to run if that is a real device.

Keep the file names: the READMEs of published crates point at them.

## The NuttX simulator

Unpack [NuttX](https://archive.apache.org/dist/nuttx/) 13.1.1 and its apps as
`nuttx/` and `apps/`, side by side. To get an ordinary `nsh>` prompt, edit
`nuttx/boards/sim/sim/sim/configs/nsh/defconfig`: remove the lines with
`CONFIG_ETC_`, `COVERAGE`, `GCOV`, `NXINIT`, `OSTEST` and `EXAMPLES_GPIO`, set
`CONFIG_INIT_ENTRYPOINT="nsh_main"`, and add `CONFIG_LINE_MAX=64`. Then:

```sh
cd nuttx
./tools/configure.sh -l -a ../apps sim:nsh    # needs kconfig-frontends or kconfiglib
make -j
```
