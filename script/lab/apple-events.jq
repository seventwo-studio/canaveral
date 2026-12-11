def fence:
  "^(launcher lost; attempting detach|launcher loss source: (parent exit|control pipe ended|attachment transport failed)|detach pause confirmed; reconnect grace started|detach pause unconfirmed; requesting framework stop|framework stop requested|framework stop proof persisted|framework stop proof persistence failed|framework stop unconfirmed; watchdog remains armed|control pause confirmed|control pause unconfirmed|control stop requested|watchdog fallback: (deadline|parent|sleep|stop))$";

def install:
  "(?:[0-9]+(?:[.][0-9]+)?(?:[eE][+-]?[0-9]+)?)" as $progress |
  "^(install framework state=[0-9]+|checking for install halt; framework state=[0-9]+|install guest-stop delegate called|install error-stop delegate called; code=-?[0-9]+|installer callback succeeded; (framework stop wait expired|framework halt verified|state=[0-9]+ progress=" + $progress + ")|installer callback failed; state=[0-9]+ progress=" + $progress + " code=-?[0-9]+)$";

select((.processID // $pid) == $pid and (.timestamp | type) == "string")
| select(.eventMessage? | strings | test(if $category == "fence" then fence else install end))
| {timestamp, processID: $pid, category: $category, eventMessage}
