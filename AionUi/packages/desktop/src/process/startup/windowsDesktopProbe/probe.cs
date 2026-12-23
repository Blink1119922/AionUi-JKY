// SPDX-License-Identifier: Apache-2.0

using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

internal static class DesktopProbe
{
    private const int UoiFlags = 1;
    private const int UoiName = 2;
    private const int UoiIo = 6;
    private const int WsfVisible = 1;
    private const uint DesktopReadObjects = 1;

    [StructLayout(LayoutKind.Sequential)]
    private struct UserObjectFlags
    {
        public int Inherit;
        public int Reserved;
        public int Flags;
    }

    [DllImport("user32.dll", SetLastError = true)]
    private static extern IntPtr GetProcessWindowStation();

    [DllImport("user32.dll", SetLastError = true)]
    private static extern IntPtr GetThreadDesktop(uint threadId);

    [DllImport("kernel32.dll")]
    private static extern uint GetCurrentThreadId();

    [DllImport("user32.dll", SetLastError = true)]
    private static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint access);

    [DllImport("user32.dll")]
    private static extern bool CloseDesktop(IntPtr desktop);

    [DllImport("user32.dll", EntryPoint = "GetUserObjectInformationW", SetLastError = true)]
    private static extern bool ReadFlags(
        IntPtr handle, int index, out UserObjectFlags flags, int size, out int needed);

    [DllImport("user32.dll", EntryPoint = "GetUserObjectInformationW", SetLastError = true)]
    private static extern bool ReadInt(
        IntPtr handle, int index, out int value, int size, out int needed);

    [DllImport("user32.dll", EntryPoint = "GetUserObjectInformationW", CharSet = CharSet.Unicode,
        ExactSpelling = true, SetLastError = true)]
    private static extern bool ReadName(
        IntPtr handle, int index, StringBuilder name, int size, out int needed);

    private static Win32Exception LastError(string operation)
    {
        int error = Marshal.GetLastWin32Error();
        return new Win32Exception(error, operation + " failed (Win32 " + error + ")");
    }

    private static string NameOf(IntPtr handle)
    {
        int bytes;
        ReadName(handle, UoiName, null, 0, out bytes);
        if (bytes < sizeof(char)) throw LastError("GetUserObjectInformation(UOI_NAME)");

        var name = new StringBuilder(bytes / sizeof(char));
        if (!ReadName(handle, UoiName, name, bytes, out bytes))
            throw LastError("GetUserObjectInformation(UOI_NAME)");
        return name.ToString();
    }

    private static string ReadInputName()
    {
        // Secure input desktops can deny access. UOI_IO already gives the verdict in this case.
        IntPtr input = OpenInputDesktop(0, false, DesktopReadObjects);
        if (input == IntPtr.Zero) return "<unavailable: Win32 " + Marshal.GetLastWin32Error() + ">";
        try
        {
            return NameOf(input);
        }
        catch (Win32Exception error)
        {
            return "<unavailable: Win32 " + error.NativeErrorCode + ">";
        }
        finally
        {
            CloseDesktop(input);
        }
    }

    private static int Main()
    {
        using (var output = new StreamWriter(Console.OpenStandardOutput(), new UTF8Encoding(false)))
        {
            return Inspect(output);
        }
    }

    private static int Inspect(TextWriter output)
    {
        try
        {
            IntPtr station = GetProcessWindowStation();
            if (station == IntPtr.Zero) throw LastError("GetProcessWindowStation");
            IntPtr desktop = GetThreadDesktop(GetCurrentThreadId());
            if (desktop == IntPtr.Zero) throw LastError("GetThreadDesktop");

            int needed;
            UserObjectFlags flags;
            if (!ReadFlags(station, UoiFlags, out flags, Marshal.SizeOf(typeof(UserObjectFlags)), out needed))
                throw LastError("GetUserObjectInformation(UOI_FLAGS)");

            string desktopName = NameOf(desktop);
            string current = "station=" + NameOf(station) + " desktop=" + desktopName;
            if ((flags.Flags & WsfVisible) == 0)
            {
                output.WriteLine(current + " inputDesktop=<non-interactive window station>");
                return 10;
            }

            int receivesInput;
            if (!ReadInt(desktop, UoiIo, out receivesInput, sizeof(int), out needed))
                throw LastError("GetUserObjectInformation(UOI_IO)");

            // UOI_IO identifies the active desktop without assuming a particular desktop name.
            output.WriteLine(current + " inputDesktop=" + (receivesInput != 0 ? desktopName : ReadInputName()));
            return receivesInput != 0 ? 0 : 11;
        }
        catch (Win32Exception error)
        {
            Console.Error.WriteLine(error.Message);
            return 12;
        }
    }
}
