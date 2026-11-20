using Microsoft.VisualStudio.TestTools.UnitTesting;

namespace MSTest.Shapes;

[TestClass]
public class MSTestTests
{
    [TestMethod]
    public void Plain_Method() { }

    [TestMethod]
    [TestCategory("slow")]
    public void Method_With_Category() { }

    [DataTestMethod]
    [DataRow(1)]
    [DataRow(2)]
    public void Data_Rows(int number) { }

    [TestMethod]
    [DataRow(3)]
    public void Test_Method_With_Data_Row(int number) { }

    [TestMethod]
    [Ignore]
    public void Ignored_Method() { }

    [TestMethod]
    public async Task Async_Method() => await Task.CompletedTask;

    [TestMethod]
    public void Mentions_In_Body()
    {
        var name = nameof(TestMethodAttribute);
        Assert.IsNotNull(name);
    }
}

[TestClass]
public class SecondMSTestClass
{
    [TestMethod]
    public void In_The_Second_Class() { }
}
