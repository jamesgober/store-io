# What each disk tells Windows of its write cache. Reads only.
param([int[]]$Disks = @(0))
Add-Type -TypeDefinition @'
using System; using System.IO; using System.Runtime.InteropServices; using Microsoft.Win32.SafeHandles;
public static class Told {
  [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
  static extern SafeFileHandle CreateFileW(string n, uint a, uint s, IntPtr p, uint c, uint f, IntPtr t);
  [DllImport("kernel32.dll", SetLastError=true)]
  static extern bool DeviceIoControl(SafeFileHandle h, uint c, byte[] i, int il, byte[] o, int ol, out int n, IntPtr v);
  static string Ask(string path, uint access, uint code, byte[] i, int len, Func<byte[], string> say) {
    using (var h = CreateFileW(path, access, 3, IntPtr.Zero, 3, 0, IntPtr.Zero)) {
      if (h.IsInvalid) return "no access (" + Marshal.GetLastWin32Error() + ")";
      var o = new byte[len]; int n;
      if (!DeviceIoControl(h, code, i, i.Length, o, len, out n, IntPtr.Zero)) return "error " + Marshal.GetLastWin32Error();
      return say(o);
    }
  }
  public static string Property(string path) {
    var q = new byte[12]; q[0] = 4; // StorageDeviceWriteCacheProperty
    return Ask(path, 0, 0x2D1400, q, 32, o => {
      Func<int, uint> at = k => BitConverter.ToUInt32(o, k);
      string[] type = { "unknown", "none", "write back", "write through" };
      string[] on = { "unknown", "disabled", "enabled" };
      string[] wt = { "unknown", "not supported", "supported" };
      return "cache " + type[at(8)] + ", " + on[at(12)] + "; write-through " + wt[at(20)]
        + "; flush " + (o[24] != 0) + "; power protected by setting " + (o[25] != 0);
    });
  }
  public static string Cache(string path) {
    return Ask(path, 0x80000000, 0x740D4, new byte[0], 24, o => "write cache enabled " + (o[2] != 0));
  }
}
'@
foreach ($d in $Disks) {
    $p = "\\.\PhysicalDrive$d"
    "TOLD disk ${d}: StorageDeviceWriteCacheProperty: $([Told]::Property($p))"
    "TOLD disk ${d}: IOCTL_DISK_GET_CACHE_INFORMATION: $([Told]::Cache($p))"
}
