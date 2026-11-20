using Xunit;

namespace Xunit.Shapes;

// A derived attribute with no constructor of its own.
public sealed class QuickFactAttribute : FactAttribute
{
}

// A derived attribute of a derived attribute, with a constructor that calls base.
public sealed class VeryQuickFactAttribute : QuickFactAttributeBase
{
    public VeryQuickFactAttribute() : base()
    {
    }
}

public class QuickFactAttributeBase : FactAttribute
{
}

// A derived theory.
public sealed class QuickTheoryAttribute : TheoryAttribute
{
}
