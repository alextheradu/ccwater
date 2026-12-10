# ccwater

Estimate how much water your AI coding tool usage consumed, from the logs already on your
machine. Nothing leaves your computer.

Work in progress. Today it reads Claude Code logs and prints token totals per model; the water
estimate comes next. Every water figure it will print is an **estimate**, shown as a
low / mid / high range.

```sh
cargo run --release
```

## Credits

Modeled on [ccusage](https://github.com/ryoppippi/ccusage) by ryoppippi (MIT), which worked
out how to read these logs and dedupe them.
