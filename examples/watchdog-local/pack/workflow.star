# The first draft: the task exits 1, so the run fails and the watchdog has something to repair.
step = command(name = "step", run = "exit 1")
workflow(type = "playbook", tasks = [step], result = step)
