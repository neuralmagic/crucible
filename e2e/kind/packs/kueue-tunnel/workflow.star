probe = command(name = "probe", run = "python3 tunnel_probe.py")

workflow(type = "playbook", tasks = [probe], result = probe)
