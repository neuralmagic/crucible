# What the demo's scripted provider returns: the same task, now printing a JSON result.
step = command(name = "step", run = "echo '{}'")
workflow(type = "playbook", tasks = [step], result = step)
