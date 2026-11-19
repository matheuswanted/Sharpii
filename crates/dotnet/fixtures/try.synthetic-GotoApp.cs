using System.Text;

public class Program
{
    static int counter;

    public static async Task Main(string[] args)
    {
        if (args.Length > 0 && args[0] == "throw") { ThrowCase(); return; }
        Linear();
        Guarded();
        Other();
        await AsyncWork();
        Console.WriteLine("done");
    }

    static void Linear()
    {
        int a = 1;                                  // L_A
        Console.WriteLine("side-effect-1 a=" + a);  // L_S1
        a = a + 10;                                 // L_B
        Console.WriteLine("side-effect-2 a=" + a);  // L_S2
        a = a + 100;                                // L_C
        Console.WriteLine("side-effect-3 a=" + a);  // L_S3
        counter = a;                                // L_D
    }

    static void Guarded()
    {
        int g = 0;                                  // G_START
        try
        {
            g = 1;                                  // G_TRY1
            g = 2;                                  // G_TRY2
        }
        catch (Exception)
        {
            g = -1;                                 // G_CATCH
        }
        finally
        {
            g += 100;                               // G_FINALLY
        }
        Console.WriteLine("guarded " + g);          // G_AFTER
    }

    static void ThrowCase()
    {
        int t = 0;                                  // T_START
        try
        {
            t = 1;                                  // T_BEFORE
            throw new InvalidOperationException("boom");   // T_THROW
        }
        catch (InvalidOperationException)
        {
            t = 2;                                  // T_CATCH
        }
        Console.WriteLine("throw case t=" + t);     // T_END
    }

    static void Other()
    {
        int o = 5;                                  // O_START
        o++;                                        // O_NEXT
        Console.WriteLine("other " + o);            // O_END
    }

    static async Task AsyncWork()
    {
        int w = 1;                                  // W_START
        await Task.Delay(10);                       // W_AWAIT
        w += 1;                                     // W_AFTER1
        w += 2;                                     // W_AFTER2
        Console.WriteLine("async " + w);            // W_END
    }
}
