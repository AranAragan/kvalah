import errno
import json
import os
import socket
import sys

with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
    peer.settimeout(2.5)
    try:
        peer.connect(sys.argv[1])
        code = "CONNECTED"
    except OSError as error:
        code = errno.errorcode.get(error.errno, type(error).__name__)
print(json.dumps({"code": code, "uid": os.geteuid()}))
