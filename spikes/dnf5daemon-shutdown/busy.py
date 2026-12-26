#!/usr/bin/python3
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
# Holds a dnf5daemon session open and has it fetch every repo's metadata.
import time
from gi.repository import Gio, GLib
b = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
def call(path, iface, m, args, t=600000):
    return b.call_sync('org.rpm.dnf.v0', path, iface, m, args, None, 0, t, None)
p = call('/org/rpm/dnf/v0', 'org.rpm.dnf.v0.SessionManager', 'open_session',
         GLib.Variant('(a{sv})', ({'load_system_repo': GLib.Variant('b', True), 'load_available_repos': GLib.Variant('b', True)},))).unpack()[0]
print('session', p, flush=True)
t = time.time()
try:
    print('read_all_repos', call(p, 'org.rpm.dnf.v0.Base', 'read_all_repos', None).unpack(), round(time.time()-t, 1), flush=True)
except GLib.Error as e:
    print('error after', round(time.time()-t, 1), e.message, flush=True)
