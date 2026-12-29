# Recovery after a second interruption

The authority switch saves the target machine and the source copy ID together.
A later cleanup holds its own operation ID while deleting the original copy.
If cleanup dies, the original ID stays authoritative. Diagnostics and recovery
must never append another source copy under the cleanup ID. Legacy incoming
and unretired transfer hints carry no independent permission to delete.
The copy lock verifies the original physical identity before a destructive step.
