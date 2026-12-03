## 2. The install script
<!-- summary: golem install-script writes it; golem runs it before each flow -->

Without a script, golem expects the app to be installed already. A script builds and installs it before each flow:

```bash
golem install-script --list                                  # templates
golem install-script --template expo --app app --path .      # no prompts; adds it to [[apps]]
golem install-script --print expo                            # or: the template on stdout
```

See [Quick start](app-install.md#quick-start) and [Frameworks](app-install.md#frameworks-the-scaffold-supports). `golem doctor` checks the tools the scripts and golem need.
