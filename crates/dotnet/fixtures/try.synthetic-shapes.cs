// Synthetic: hand-written shapes for the skipped-finally detection. Not from the target solution.
public class Shapes
{
    void OneLine()
    {
        try { first(); } finally { second(); }
    }

    void Nested()
    {
        try
        {
            outerBefore();
            try
            {
                inner();
            }
            finally
            {
                innerFinally();
            }
            outerAfterInner();
        }
        finally
        {
            outerFinally();
        }
        afterAll();
    }

    void Lambda()
    {
        try
        {
            Action action = () =>
            {
                inLambda();
                alsoInLambda();
            };
            action();
        }
        finally
        {
            cleanup();
        }
        afterLambdaTry();
    }

    void CatchOnly()
    {
        try
        {
            risky();
        }
        catch (Exception)
        {
            handle();
        }
        afterCatchOnly();
    }

    void CatchWithFinally()
    {
        try
        {
            risky2();
        }
        catch (Exception)
        {
            handle2();
        }
        finally
        {
            cleanup2();
        }
        afterCatchWithFinally();
    }
}
